package config

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func write(t *testing.T, body string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "config.json")
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

const minimal = `{
  "servers": {
    "redmine": {"transport": "http", "url": "http://127.0.0.1:8888/mcp"}
  }
}`

func TestLoadDefaults(t *testing.T) {
	c, err := Load(write(t, minimal))
	if err != nil {
		t.Fatal(err)
	}
	if c.Path != "/mcp" {
		t.Fatalf("path = %q", c.Path)
	}
	got, err := c.ListenAddrs()
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != 1 || got[0] != "127.0.0.1:8930" {
		t.Fatalf("listen = %v", got)
	}
	if c.IdleTimeout.Value() != 60*time.Second || c.ConnectTimeout.Value() != 10*time.Second ||
		c.CallTimeout.Value() != 120*time.Second || c.SchemaTTL.Value() != 5*time.Minute ||
		c.UploadTTL.Value() != 15*time.Minute {
		t.Fatalf("timeouts: %v %v %v %v %v", c.IdleTimeout, c.ConnectTimeout, c.CallTimeout, c.SchemaTTL, c.UploadTTL)
	}
}

func TestLoadRejectsWhatMatters(t *testing.T) {
	cases := []struct {
		name string
		body string
		want string
	}{
		{"unknown field", `{"servers":{"a":{"transport":"http","url":"http://h"}},"bogus":1}`, "unknown field"},
		{"no servers", `{"servers":{}}`, "servers is empty"},
		{"bad transport", `{"servers":{"a":{"transport":"sse","url":"http://h"}}}`, "transport must be"},
		{"bad url", `{"servers":{"a":{"transport":"http","url":"localhost:1"}}}`, "absolute http(s)"},
		{"stdio without command", `{"servers":{"a":{"transport":"stdio"}}}`, "command is required"},
		{"bad listen", `{"listen":["127.0.0.1"],"servers":{"a":{"transport":"http","url":"http://h"}}}`, "listen"},
		{"non-loopback without token", `{"listen":["0.0.0.0:9"],"servers":{"a":{"transport":"http","url":"http://h"}}}`, "non-loopback"},
		{"path without slash", `{"path":"mcp","servers":{"a":{"transport":"http","url":"http://h"}}}`, "path must"},
		{"missing env", `{"servers":{"a":{"transport":"http","url":"http://h","headers":{"Authorization":"Bearer ${NOPE}"}}}}`, "NOPE"},
		{"missing env in upload_url", `{"servers":{"a":{"transport":"http","url":"http://h","upload_url":"http://h/upload?x=${NOPE_UPLOAD}"}}}`, "NOPE_UPLOAD"},
		{"bad duration", `{"idle_timeout":"60","servers":{"a":{"transport":"http","url":"http://h"}}}`, "duration"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := Load(write(t, tc.body))
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("err = %v, want substring %q", err, tc.want)
			}
		})
	}
}

func TestLoadExpandsEnv(t *testing.T) {
	t.Setenv("TEST_TOKEN", "s3cret")
	body := `{
	  "token": "${TEST_TOKEN}",
	  "status_token": "${TEST_TOKEN}",
	  "listen": ["127.0.0.1:1"],
	  "servers": {
	    "a": {
	      "transport": "http",
	      "url": "http://127.0.0.1:2/mcp",
	      "upload_url": "http://127.0.0.1:${TEST_UPLOAD_PORT}/upload",
	      "headers": {"Authorization": "Bearer ${TEST_TOKEN}"}
	    }
	  }
	}`
	t.Setenv("TEST_UPLOAD_PORT", "9999")
	c, err := Load(write(t, body))
	if err != nil {
		t.Fatal(err)
	}
	if c.Token != "s3cret" || c.Servers["a"].Headers["Authorization"] != "Bearer s3cret" {
		t.Fatalf("expansion failed: %#v", c)
	}
	if got := c.Servers["a"].UploadURL; got != "http://127.0.0.1:9999/upload" {
		t.Fatalf("upload_url = %q", got)
	}
}

func TestListenAddrsSplitsCommas(t *testing.T) {
	c := &Config{Listen: []string{"127.0.0.1:1, 127.0.0.1:2", " , ", "127.0.0.1:3"}}
	addrs, err := c.ListenAddrs()
	if err != nil {
		t.Fatal(err)
	}
	want := []string{"127.0.0.1:1", "127.0.0.1:2", "127.0.0.1:3"}
	if len(addrs) != len(want) {
		t.Fatalf("listen = %v", addrs)
	}
	for i := range want {
		if addrs[i] != want[i] {
			t.Fatalf("listen = %v, want %v", addrs, want)
		}
	}
}

func TestUploadURLDerivation(t *testing.T) {
	cases := []struct {
		name, url, explicit, want string
	}{
		{"plain", "http://h:1/mcp", "", "http://h:1/upload"},
		{"sub-uri", "http://h:1/redmine/mcp", "", "http://h:1/redmine/upload"},
		{"no mcp suffix", "http://h:1/base", "", "http://h:1/base/upload"},
		{"explicit wins", "http://h:1/mcp", "http://other/up", "http://other/up"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			body := `{"servers":{"a":{"transport":"http","url":"` + tc.url + `"`
			if tc.explicit != "" {
				body += `,"upload_url":"` + tc.explicit + `"`
			}
			body += `}}}`
			c, err := Load(write(t, body))
			if err != nil {
				t.Fatal(err)
			}
			if got := c.Servers["a"].UploadURL; got != tc.want {
				t.Fatalf("upload_url = %q, want %q", got, tc.want)
			}
		})
	}
}

func TestUploadPolicy(t *testing.T) {
	t.Setenv("TEST_UPLOAD_URL", "http://127.0.0.1:9999/upload")
	body := `{
	  "upload_ttl": "30m",
	  "servers": {
	    "legacy": {"transport": "http", "url": "http://h/mcp"},
	    "custom": {"transport": "stdio", "command": ["/bin/true"],
	               "upload": {"mode": "inline_base64"}},
	    "remote": {"transport": "stdio", "command": ["/bin/true"],
	               "upload": {"mode": "http_upload", "url": "${TEST_UPLOAD_URL}"}},
	    "url-override": {"transport": "http", "url": "http://h/mcp",
	                     "upload_url": "http://old/upload",
	                     "upload": {"url": "http://new/upload"}}
	  }
	}`
	c, err := Load(write(t, body))
	if err != nil {
		t.Fatal(err)
	}
	if c.UploadTTL.Value() != 30*time.Minute {
		t.Fatalf("upload_ttl = %v", c.UploadTTL)
	}
	if mode, target := c.Servers["legacy"].EffectiveUpload(); mode != "http_upload" || target != "http://h/upload" {
		t.Fatalf("legacy effective = %q %q", mode, target)
	}
	if mode, _ := c.Servers["custom"].EffectiveUpload(); mode != "inline_base64" {
		t.Fatalf("custom mode = %q", mode)
	}
	if mode, target := c.Servers["remote"].EffectiveUpload(); mode != "http_upload" || target != "http://127.0.0.1:9999/upload" {
		t.Fatalf("remote effective = %q %q", mode, target)
	}
	if mode, target := c.Servers["url-override"].EffectiveUpload(); mode != "http_upload" || target != "http://new/upload" {
		t.Fatalf("url override effective = %q %q", mode, target)
	}

	bad := []struct{ name, body, want string }{
		{"bad mode", `{"servers":{"a":{"transport":"stdio","command":["x"],"upload":{"mode":"ftp"}}}}`, "upload.mode"},
		{"bad url", `{"servers":{"a":{"transport":"stdio","command":["x"],"upload":{"mode":"http_upload","url":"not-a-url"}}}}`, "upload.url"},
		{"http mode without target", `{"servers":{"a":{"transport":"stdio","command":["x"],"upload":{"mode":"http_upload"}}}}`, "http_upload requires"},
	}
	for _, tc := range bad {
		t.Run(tc.name, func(t *testing.T) {
			_, err := Load(write(t, tc.body))
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("err = %v, want %q", err, tc.want)
			}
		})
	}
}

func TestPerUpstreamIdleTimeout(t *testing.T) {
	c, err := Load(write(t, `{"servers":{"a":{"transport":"http","url":"http://h","idle_timeout":"10m"}}}`))
	if err != nil {
		t.Fatal(err)
	}
	if got := c.Servers["a"].IdleTimeout.Value(); got != 10*time.Minute {
		t.Fatalf("idle_timeout = %v, want 10m", got)
	}
	_, err = Load(write(t, `{"servers":{"a":{"transport":"http","url":"http://h","idle_timeout":"-1s"}}}`))
	if err == nil || !strings.Contains(err.Error(), "idle_timeout") {
		t.Fatalf("negative idle_timeout err = %v", err)
	}
}

func TestManagementConfig(t *testing.T) {
	t.Setenv("TEST_ADMIN", "admin-secret")
	t.Setenv("TEST_MGMT_PORT", "8931")
	body := `{
	  "management": {
	    "listen": ["127.0.0.1:${TEST_MGMT_PORT}"],
	    "token": "${TEST_ADMIN}"
	  },
	  "servers": {"a": {"transport": "http", "url": "http://h"}}
	}`
	c, err := Load(write(t, body))
	if err != nil {
		t.Fatal(err)
	}
	if got := c.ManagementAddrs(); len(got) != 1 || got[0] != "127.0.0.1:8931" {
		t.Fatalf("management addrs = %v", got)
	}
	if c.Management.Token != "admin-secret" {
		t.Fatalf("management token was not expanded")
	}

	_, err = Load(write(t, `{"management":{"listen":["127.0.0.1:1"]},"servers":{"a":{"transport":"http","url":"http://h"}}}`))
	if err == nil || !strings.Contains(err.Error(), "management.token") {
		t.Fatalf("missing management token err = %v", err)
	}
	_, err = Load(write(t, `{"management":{"listen":["127.0.0.1"],"token":"x"},"servers":{"a":{"transport":"http","url":"http://h"}}}`))
	if err == nil || !strings.Contains(err.Error(), "management listen") {
		t.Fatalf("bad management listen err = %v", err)
	}
}

func TestMaxUploadDefaultAndOverride(t *testing.T) {
	c, err := Load(write(t, minimal))
	if err != nil {
		t.Fatal(err)
	}
	if c.MaxUpload != 25<<20 {
		t.Fatalf("default max_upload = %d", c.MaxUpload)
	}

	c, err = Load(write(t, `{"max_upload":1024,"servers":{"a":{"transport":"http","url":"http://h"}}}`))
	if err != nil {
		t.Fatal(err)
	}
	if c.MaxUpload != 1024 {
		t.Fatalf("max_upload = %d", c.MaxUpload)
	}
}
