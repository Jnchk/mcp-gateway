package mgmt

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"

	"github.com/Jnchk/mcp-gateway/internal/config"
	"github.com/Jnchk/mcp-gateway/internal/registry"
)

type fakeSession struct {
	tools []*mcp.Tool
}

func (f *fakeSession) ListTools(context.Context, *mcp.ListToolsParams) (*mcp.ListToolsResult, error) {
	return &mcp.ListToolsResult{Tools: f.tools}, nil
}
func (f *fakeSession) CallTool(context.Context, *mcp.CallToolParams) (*mcp.CallToolResult, error) {
	return &mcp.CallToolResult{Content: []mcp.Content{&mcp.TextContent{Text: "ok"}}}, nil
}
func (f *fakeSession) Close() error { return nil }

const rawV1 = `{
  "listen": ["127.0.0.1:8930"],
  "token": "mcp-token",
  "servers": {
    "alpha": {"transport": "http", "url": "http://127.0.0.1:9001/mcp"}
  }
}`

func newTestManager(t *testing.T, raw string) (*Manager, string) {
	t.Helper()
	path := filepath.Join(t.TempDir(), "config.json")
	if err := os.WriteFile(path, []byte(raw), 0o600); err != nil {
		t.Fatal(err)
	}
	cfg, err := config.Parse([]byte(raw))
	if err != nil {
		t.Fatal(err)
	}
	reg := registry.New(cfg, registry.Options{
		Dial: func(context.Context, string, config.Upstream) (registry.Session, error) {
			return &fakeSession{tools: []*mcp.Tool{{Name: "t1"}, {Name: "t2"}}}, nil
		},
		ConnectTimeout: time.Second,
		CallTimeout:    time.Second,
		SchemaTTL:      time.Minute,
	})
	t.Cleanup(reg.Close)
	return New(path, cfg, []byte(raw), reg, Options{WatchInterval: 10 * time.Millisecond}), path
}

func waitEvent(t *testing.T, ch <-chan Event, typ string, timeout time.Duration) Event {
	t.Helper()
	deadline := time.After(timeout)
	for {
		select {
		case ev := <-ch:
			if ev.Type == typ {
				return ev
			}
		case <-deadline:
			t.Fatalf("timed out waiting for event %q", typ)
		}
	}
}

func TestWatcherReloadsAndKeepsOldConfigOnFailure(t *testing.T) {
	m, path := newTestManager(t, rawV1)
	ch, cancel := m.Subscribe()
	defer cancel()
	ctx, stop := context.WithCancel(context.Background())
	defer stop()
	m.Start(ctx)

	v2 := strings.Replace(rawV1, `"servers": {`, `"servers": {
    "beta": {"transport": "http", "url": "http://127.0.0.1:9002/mcp"},`, 1)
	if err := os.WriteFile(path, []byte(v2), 0o600); err != nil {
		t.Fatal(err)
	}
	ev := waitEvent(t, ch, "config.reloaded", 2*time.Second)
	if ev.ConfigRev != 2 || ev.Changes == nil || len(ev.Changes.Added) != 1 || ev.Changes.Added[0] != "beta" {
		t.Fatalf("reload event = %#v", ev)
	}
	if !m.Registry().HasServer("beta") {
		t.Fatal("beta not active after reload")
	}

	bad := `{"servers":{"alpha":{"transport":"sse","url":"http://h"}}}`
	if err := os.WriteFile(path, []byte(bad), 0o600); err != nil {
		t.Fatal(err)
	}
	fail := waitEvent(t, ch, "config.reload_failed", 2*time.Second)
	if fail.ConfigRev != 2 || fail.Error == "" {
		t.Fatalf("failed event = %#v", fail)
	}
	st := m.State()
	if st.ConfigRev != 2 || st.ReloadError == nil || !strings.Contains(*st.ReloadError, "transport") {
		t.Fatalf("state after bad reload = %#v", st)
	}
	if !m.Registry().HasServer("beta") {
		t.Fatal("bad reload replaced the active config")
	}

	v3 := `{
  "listen": ["127.0.0.1:8930"],
  "token": "mcp-token",
  "idle_timeout": "90s",
  "servers": {
    "alpha": {"transport": "http", "url": "http://127.0.0.1:9003/mcp"}
  }
}`
	if err := os.WriteFile(path, []byte(v3), 0o600); err != nil {
		t.Fatal(err)
	}
	ev = waitEvent(t, ch, "config.reloaded", 2*time.Second)
	if ev.ConfigRev != 3 || !ev.RestartRequired {
		t.Fatalf("v3 event = %#v", ev)
	}
	if ev.Changes == nil || len(ev.Changes.Changed) != 1 || ev.Changes.Changed[0] != "alpha" {
		t.Fatalf("v3 changes = %#v", ev.Changes)
	}
	if m.Registry().HasServer("beta") {
		t.Fatal("removed upstream still active")
	}
	if st := m.State(); st.ReloadError != nil || !st.RestartRequired {
		t.Fatalf("state after v3 = %#v", st)
	}
}

func TestReplaceAndUpstreamCRUD(t *testing.T) {
	m, path := newTestManager(t, rawV1)

	st, err := m.UpdateUpstream("beta", []byte(`{"transport":"http","url":"http://127.0.0.1:9002/mcp"}`), nil)
	if err != nil {
		t.Fatal(err)
	}
	if st.ConfigRev != 2 || !m.Registry().HasServer("beta") {
		t.Fatalf("state = %#v", st)
	}
	onDisk, _ := os.ReadFile(path)
	if !strings.Contains(string(onDisk), `"beta"`) {
		t.Fatalf("beta not written to config: %s", onDisk)
	}
	if mode := fileMode(t, path); mode != 0o600 {
		t.Fatalf("config mode = %o, want 600", mode)
	}

	old := uint64(1)
	_, err = m.UpdateUpstream("gamma", []byte(`{"transport":"http","url":"http://127.0.0.1:9004/mcp"}`), &old)
	var conflict *ConflictError
	if !errors.As(err, &conflict) || conflict.Current != 2 {
		t.Fatalf("stale If-Match err = %v", err)
	}

	before, _ := os.ReadFile(path)
	_, err = m.UpdateUpstream("beta", []byte(`{"transport":"http","url":"http://h","bogus":true}`), nil)
	var validation *ValidationError
	if !errors.As(err, &validation) {
		t.Fatalf("invalid upstream err = %v", err)
	}
	after, _ := os.ReadFile(path)
	if !bytes.Equal(before, after) || m.State().ConfigRev != 2 {
		t.Fatal("invalid update changed config or revision")
	}

	cur := uint64(2)
	st, err = m.DeleteUpstream("beta", &cur)
	if err != nil {
		t.Fatal(err)
	}
	if st.ConfigRev != 3 || m.Registry().HasServer("beta") {
		t.Fatalf("delete state = %#v", st)
	}
	if _, err = m.DeleteUpstream("beta", nil); !errors.Is(err, ErrNotFound) {
		t.Fatalf("second delete err = %v", err)
	}

	newRaw := strings.Replace(rawV1, `"token": "mcp-token"`, `"token": "mcp-token-2"`, 1)
	cur = uint64(3)
	st, err = m.ReplaceConfig([]byte(newRaw), &cur)
	if err != nil {
		t.Fatal(err)
	}
	if st.ConfigRev != 4 {
		t.Fatalf("replace state = %#v", st)
	}
	if _, err = m.ReplaceConfig([]byte(`{"servers":{}}`), nil); err == nil {
		t.Fatal("invalid replacement accepted")
	}
}

func fileMode(t *testing.T, path string) os.FileMode {
	t.Helper()
	st, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	return st.Mode().Perm()
}

func TestRawConfigKeepsEnvPlaceholders(t *testing.T) {
	t.Setenv("TEST_GW_TOKEN", "expanded-secret")
	raw := `{
  "token": "${TEST_GW_TOKEN}",
  "servers": {
    "alpha": {"transport": "http", "url": "http://127.0.0.1:9001/mcp",
              "headers": {"Authorization": "Bearer ${TEST_GW_TOKEN}"}}
  }
}`
	m, path := newTestManager(t, raw)
	got, _ := m.RawConfig()
	if strings.Contains(string(got), "expanded-secret") || !strings.Contains(string(got), "${TEST_GW_TOKEN}") {
		t.Fatalf("raw config leaked expanded secrets: %s", got)
	}
	if _, err := m.UpdateUpstream("beta", []byte(`{"transport":"http","url":"http://h/mcp"}`), nil); err != nil {
		t.Fatal(err)
	}
	onDisk, _ := os.ReadFile(path)
	if strings.Contains(string(onDisk), "expanded-secret") || !strings.Contains(string(onDisk), "${TEST_GW_TOKEN}") {
		t.Fatalf("rewrite expanded placeholders: %s", onDisk)
	}
}

func TestHandlerAuthAndStatus(t *testing.T) {
	m, _ := newTestManager(t, rawV1)
	h := Handler(m, "admin-secret")

	cases := []struct {
		name   string
		header string
		want   int
	}{
		{"missing", "", http.StatusUnauthorized},
		{"wrong", "Bearer nope", http.StatusUnauthorized},
		{"right", "Bearer admin-secret", http.StatusOK},
	}
	for _, tc := range cases {
		req := httptest.NewRequest(http.MethodGet, "/api/v1/status", nil)
		if tc.header != "" {
			req.Header.Set("Authorization", tc.header)
		}
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, req)
		if rec.Code != tc.want {
			t.Fatalf("%s status = %d, want %d", tc.name, rec.Code, tc.want)
		}
	}

	req := httptest.NewRequest(http.MethodGet, "/api/v1/status", nil)
	req.Header.Set("Authorization", "Bearer admin-secret")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	var doc statusResponse
	if err := json.Unmarshal(rec.Body.Bytes(), &doc); err != nil {
		t.Fatal(err)
	}
	if doc.ConfigRev != 1 || doc.RestartRequired || doc.ReloadError != nil || len(doc.Servers) != 1 || doc.Servers[0].Name != "alpha" {
		t.Fatalf("status doc = %#v", doc)
	}

	disabled := httptest.NewRecorder()
	Handler(m, "").ServeHTTP(disabled, httptest.NewRequest(http.MethodGet, "/api/v1/status", nil))
	if disabled.Code != http.StatusNotFound {
		t.Fatalf("disabled status = %d", disabled.Code)
	}
}

func doJSON(t *testing.T, h http.Handler, method, path, body, ifMatch string) *httptest.ResponseRecorder {
	t.Helper()
	req := httptest.NewRequest(method, path, strings.NewReader(body))
	req.Header.Set("Authorization", "Bearer admin-secret")
	if ifMatch != "" {
		req.Header.Set("If-Match", ifMatch)
	}
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	return rec
}

func TestHandlerUpstreamsConfigAndReload(t *testing.T) {
	m, path := newTestManager(t, rawV1)
	h := Handler(m, "admin-secret")

	rec := doJSON(t, h, http.MethodPut, "/api/v1/upstreams/beta",
		`{"transport":"http","url":"http://127.0.0.1:9002/mcp"}`, "1")
	if rec.Code != http.StatusOK {
		t.Fatalf("put upstream = %d %s", rec.Code, rec.Body)
	}
	var st State
	if err := json.Unmarshal(rec.Body.Bytes(), &st); err != nil {
		t.Fatal(err)
	}
	if st.ConfigRev != 2 {
		t.Fatalf("put state = %#v", st)
	}

	rec = doJSON(t, h, http.MethodPut, "/api/v1/upstreams/gamma",
		`{"transport":"http","url":"http://127.0.0.1:9003/mcp"}`, "1")
	if rec.Code != http.StatusConflict {
		t.Fatalf("stale put = %d %s", rec.Code, rec.Body)
	}
	var conflict struct {
		ConfigRev uint64 `json:"config_rev"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &conflict)
	if conflict.ConfigRev != 2 {
		t.Fatalf("conflict body = %s", rec.Body)
	}

	rec = doJSON(t, h, http.MethodPut, "/api/v1/upstreams/bad",
		`{"transport":"nope"}`, "")
	if rec.Code != http.StatusUnprocessableEntity {
		t.Fatalf("invalid put = %d %s", rec.Code, rec.Body)
	}

	rec = doJSON(t, h, http.MethodGet, "/api/v1/upstreams", "", "")
	if rec.Code != http.StatusOK {
		t.Fatalf("list upstreams = %d", rec.Code)
	}
	var list struct {
		State
		Upstreams []upstreamItem `json:"upstreams"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &list); err != nil {
		t.Fatal(err)
	}
	if len(list.Upstreams) != 2 || list.Upstreams[0].Name != "alpha" || list.Upstreams[1].Name != "beta" {
		t.Fatalf("upstreams = %#v", list.Upstreams)
	}
	if !strings.Contains(string(list.Upstreams[1].Config), "9002") {
		t.Fatalf("raw upstream config = %s", list.Upstreams[1].Config)
	}

	rec = doJSON(t, h, http.MethodPost, "/api/v1/upstreams/alpha/probe", "", "")
	if rec.Code != http.StatusOK {
		t.Fatalf("probe = %d %s", rec.Code, rec.Body)
	}
	var probe struct {
		Name  string `json:"name"`
		Tools int    `json:"tools"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &probe)
	if probe.Name != "alpha" || probe.Tools != 2 {
		t.Fatalf("probe response = %s", rec.Body)
	}
	if rec = doJSON(t, h, http.MethodPost, "/api/v1/upstreams/missing/probe", "", ""); rec.Code != http.StatusNotFound {
		t.Fatalf("missing probe = %d", rec.Code)
	}

	rec = doJSON(t, h, http.MethodGet, "/api/v1/config", "", "")
	if rec.Code != http.StatusOK {
		t.Fatalf("get config = %d", rec.Code)
	}
	var cfgResp struct {
		State
		Config json.RawMessage `json:"config"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &cfgResp)
	if cfgResp.ConfigRev != 2 || !strings.Contains(string(cfgResp.Config), `"beta"`) {
		t.Fatalf("config response = %s", rec.Body)
	}
	rec = doJSON(t, h, http.MethodPut, "/api/v1/config", `{"servers":{}}`, "")
	if rec.Code != http.StatusUnprocessableEntity {
		t.Fatalf("invalid config put = %d %s", rec.Code, rec.Body)
	}

	// Agent-style direct file edit + manual reload.
	onDisk, _ := os.ReadFile(path)
	edited := strings.Replace(string(onDisk), "9001", "9011", 1)
	if err := os.WriteFile(path, []byte(edited), 0o600); err != nil {
		t.Fatal(err)
	}
	rec = doJSON(t, h, http.MethodPost, "/api/v1/reload", "", "")
	if rec.Code != http.StatusOK {
		t.Fatalf("reload = %d %s", rec.Code, rec.Body)
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &st); err != nil {
		t.Fatal(err)
	}
	if st.ConfigRev != 3 {
		t.Fatalf("reload state = %#v", st)
	}

	rec = doJSON(t, h, http.MethodDelete, "/api/v1/upstreams/beta", "", "3")
	if rec.Code != http.StatusOK {
		t.Fatalf("delete = %d %s", rec.Code, rec.Body)
	}
	rec = doJSON(t, h, http.MethodDelete, "/api/v1/upstreams/beta", "", "")
	if rec.Code != http.StatusNotFound {
		t.Fatalf("second delete = %d", rec.Code)
	}
}

func TestEventsStream(t *testing.T) {
	m, _ := newTestManager(t, rawV1)
	ts := httptest.NewServer(Handler(m, "admin-secret"))
	defer ts.Close()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, ts.URL+"/api/v1/events", nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Authorization", "Bearer admin-secret")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK || !strings.HasPrefix(resp.Header.Get("Content-Type"), "text/event-stream") {
		t.Fatalf("events response = %d %s", resp.StatusCode, resp.Header.Get("Content-Type"))
	}
	scanner := bufio.NewScanner(resp.Body)
	readUntil := func(prefix string) string {
		t.Helper()
		for scanner.Scan() {
			line := scanner.Text()
			if strings.HasPrefix(line, prefix) {
				return line
			}
		}
		t.Fatalf("stream ended before %q (err=%v)", prefix, scanner.Err())
		return ""
	}
	readUntil(": connected")
	if _, err := m.UpdateUpstream("beta", []byte(`{"transport":"http","url":"http://127.0.0.1:9002/mcp"}`), nil); err != nil {
		t.Fatal(err)
	}
	if line := readUntil("event: "); line != "event: config.reloaded" {
		t.Fatalf("event line = %q", line)
	}
	data := readUntil("data: ")
	if !strings.Contains(data, `"config_rev":2`) || !strings.Contains(data, `"added":["beta"]`) {
		t.Fatalf("event data = %q", data)
	}
	cancel()
	_, _ = io.Copy(io.Discard, resp.Body)
}
