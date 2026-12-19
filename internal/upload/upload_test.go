package upload

import (
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/Jnchk/mcp-gateway/internal/config"
	"github.com/Jnchk/mcp-gateway/internal/registry"
)

type recorded struct {
	method, path, query, rawQuery, auth, contentType string
	body                                             string
	calls                                            int
}

func fakeUpstream(t *testing.T, status int, response string) (*httptest.Server, *recorded) {
	t.Helper()
	rec := &recorded{}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		rec.calls++
		rec.method = r.Method
		rec.path = r.URL.Path
		rec.query = r.URL.Query().Get("filename")
		rec.rawQuery = r.URL.RawQuery
		rec.auth = r.Header.Get("Authorization")
		rec.contentType = r.Header.Get("Content-Type")
		b, _ := io.ReadAll(r.Body)
		rec.body = string(b)
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(status)
		io.WriteString(w, response)
	}))
	t.Cleanup(srv.Close)
	return srv, rec
}

func TestUploadForwardsToUpstream(t *testing.T) {
	srv, rec := fakeUpstream(t, http.StatusCreated, `{"id":"tok123","filename":"report.pdf"}`)
	reg := registry.New(&config.Config{Servers: map[string]config.Upstream{
		"red": {
			Transport: "http", URL: "http://unused/mcp",
			UploadURL: srv.URL + "/upload",
			Headers:   map[string]string{"Authorization": "Bearer upstream-token"},
		},
	}}, registry.Options{ConnectTimeout: time.Second, CallTimeout: time.Second})
	t.Cleanup(reg.Close)

	h := Handler(reg, "gw-token", 1<<20)
	req := httptest.NewRequest(http.MethodPost, "/upload/red?filename=report.pdf", strings.NewReader("pdf-bytes"))
	req.Header.Set("Authorization", "Bearer gw-token")
	rec2 := httptest.NewRecorder()
	h.ServeHTTP(rec2, req)

	if rec2.Code != http.StatusCreated {
		t.Fatalf("status = %d, body = %s", rec2.Code, rec2.Body.String())
	}
	if !strings.Contains(rec2.Body.String(), "tok123") {
		t.Fatalf("body = %s", rec2.Body.String())
	}
	if rec.method != http.MethodPost || rec.path != "/upload" || rec.query != "report.pdf" {
		t.Fatalf("upstream request = %+v", rec)
	}
	if rec.auth != "Bearer upstream-token" || rec.contentType != "application/octet-stream" || rec.body != "pdf-bytes" {
		t.Fatalf("upstream headers/body = %+v", rec)
	}
}

func TestUploadPreservesUploadURLQuery(t *testing.T) {
	srv, rec := fakeUpstream(t, http.StatusCreated, `{"id":"tok"}`)
	reg := registry.New(&config.Config{Servers: map[string]config.Upstream{
		"red": {
			Transport: "http", URL: "http://unused/mcp",
			UploadURL: srv.URL + "/upload?tenant=a&x=1",
		},
	}}, registry.Options{})
	t.Cleanup(reg.Close)

	req := httptest.NewRequest(http.MethodPost, "/upload/red?filename=report.pdf", strings.NewReader("data"))
	res := httptest.NewRecorder()
	Handler(reg, "", 1<<20).ServeHTTP(res, req)
	if res.Code != http.StatusCreated {
		t.Fatalf("status = %d, body = %s", res.Code, res.Body.String())
	}
	if rec.query != "report.pdf" || !strings.Contains(rec.rawQuery, "tenant=a") || !strings.Contains(rec.rawQuery, "x=1") {
		t.Fatalf("upstream query = %q", rec.rawQuery)
	}
}

func TestUploadRequiresGatewayToken(t *testing.T) {
	reg := registry.New(&config.Config{Servers: map[string]config.Upstream{
		"red": {Transport: "http", URL: "http://unused/mcp"},
	}}, registry.Options{})
	defer reg.Close()

	req := httptest.NewRequest(http.MethodPost, "/upload/red?filename=x", strings.NewReader("x"))
	rec := httptest.NewRecorder()
	Handler(reg, "gw-token", 1<<20).ServeHTTP(rec, req)
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("status = %d", rec.Code)
	}
}

func TestUploadRejectsUnknownAndStdio(t *testing.T) {
	reg := registry.New(&config.Config{Servers: map[string]config.Upstream{
		"local": {Transport: "stdio", Command: []string{"/bin/true"}},
	}}, registry.Options{})
	defer reg.Close()

	h := Handler(reg, "", 1<<20)
	for _, path := range []string{"/upload/nope?filename=x", "/upload/local?filename=x", "/upload/?filename=x"} {
		req := httptest.NewRequest(http.MethodPost, path, strings.NewReader("x"))
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, req)
		if rec.Code != http.StatusBadRequest {
			t.Fatalf("%s status = %d", path, rec.Code)
		}
	}
}

func TestUploadRequiresFilename(t *testing.T) {
	reg := registry.New(&config.Config{Servers: map[string]config.Upstream{
		"red": {Transport: "http", URL: "http://h/mcp", UploadURL: "http://h/upload"},
	}}, registry.Options{})
	defer reg.Close()

	req := httptest.NewRequest(http.MethodPost, "/upload/red", strings.NewReader("x"))
	rec := httptest.NewRecorder()
	Handler(reg, "", 1<<20).ServeHTTP(rec, req)
	if rec.Code != http.StatusBadRequest {
		t.Fatalf("status = %d", rec.Code)
	}
}

func TestUploadEnforcesSizeCap(t *testing.T) {
	srv, rec := fakeUpstream(t, http.StatusCreated, `{}`)
	reg := registry.New(&config.Config{Servers: map[string]config.Upstream{
		"red": {Transport: "http", URL: "http://h/mcp", UploadURL: srv.URL + "/upload"},
	}}, registry.Options{})
	defer reg.Close()

	req := httptest.NewRequest(http.MethodPost, "/upload/red?filename=x", strings.NewReader("0123456789"))
	res := httptest.NewRecorder()
	Handler(reg, "", 4).ServeHTTP(res, req)
	if res.Code != http.StatusRequestEntityTooLarge {
		t.Fatalf("status = %d", res.Code)
	}
	if rec.calls != 0 {
		t.Fatalf("upstream was called %d times", rec.calls)
	}
}

func TestUploadPassesUpstreamErrorsThrough(t *testing.T) {
	srv, _ := fakeUpstream(t, http.StatusUnprocessableEntity, `{"errors":["File is too big"]}`)
	reg := registry.New(&config.Config{Servers: map[string]config.Upstream{
		"red": {Transport: "http", URL: "http://h/mcp", UploadURL: srv.URL + "/upload"},
	}}, registry.Options{})
	defer reg.Close()

	req := httptest.NewRequest(http.MethodPost, "/upload/red?filename=x", strings.NewReader("abc"))
	res := httptest.NewRecorder()
	Handler(reg, "", 1<<20).ServeHTTP(res, req)
	if res.Code != http.StatusUnprocessableEntity || !strings.Contains(res.Body.String(), "File is too big") {
		t.Fatalf("status = %d body = %s", res.Code, res.Body.String())
	}
}

func TestUploadIsPostOnly(t *testing.T) {
	reg := registry.New(&config.Config{Servers: map[string]config.Upstream{
		"red": {Transport: "http", URL: "http://h/mcp"},
	}}, registry.Options{})
	defer reg.Close()

	req := httptest.NewRequest(http.MethodGet, "/upload/red?filename=x", nil)
	res := httptest.NewRecorder()
	Handler(reg, "", 1<<20).ServeHTTP(res, req)
	if res.Code != http.StatusMethodNotAllowed {
		t.Fatalf("status = %d", res.Code)
	}
}

func TestUploadRespectsAllowDeny(t *testing.T) {
	srv, rec := fakeUpstream(t, http.StatusCreated, `{"id":"x"}`)

	cases := []struct {
		name string
		up   config.Upstream
	}{
		{"deny both writers", config.Upstream{Transport: "http", URL: "http://h/mcp", UploadURL: srv.URL + "/upload", Deny: []string{"create_issue", "update_issue"}}},
		{"allow list without writers", config.Upstream{Transport: "http", URL: "http://h/mcp", UploadURL: srv.URL + "/upload", Allow: []string{"search_issues"}}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			reg := registry.New(&config.Config{Servers: map[string]config.Upstream{"red": tc.up}}, registry.Options{})
			defer reg.Close()

			req := httptest.NewRequest(http.MethodPost, "/upload/red?filename=x", strings.NewReader("data"))
			res := httptest.NewRecorder()
			Handler(reg, "", 1<<20).ServeHTTP(res, req)
			if res.Code != http.StatusForbidden {
				t.Fatalf("status = %d, want 403", res.Code)
			}
			if rec.calls != 0 {
				t.Fatalf("upstream called %d times despite deny", rec.calls)
			}
		})
	}
}

func TestUploadAllowedViaWildcard(t *testing.T) {
	srv, _ := fakeUpstream(t, http.StatusCreated, `{"id":"x"}`)
	reg := registry.New(&config.Config{Servers: map[string]config.Upstream{
		"red": {Transport: "http", URL: "http://h/mcp", UploadURL: srv.URL + "/upload", Allow: []string{"*"}},
	}}, registry.Options{})
	defer reg.Close()

	req := httptest.NewRequest(http.MethodPost, "/upload/red?filename=x", strings.NewReader("data"))
	res := httptest.NewRecorder()
	Handler(reg, "", 1<<20).ServeHTTP(res, req)
	if res.Code != http.StatusCreated {
		t.Fatalf("status = %d", res.Code)
	}
}

func TestUploadAllowedWhenOnlyUpdateIssueIsAllowed(t *testing.T) {
	srv, _ := fakeUpstream(t, http.StatusCreated, `{"id":"x"}`)
	reg := registry.New(&config.Config{Servers: map[string]config.Upstream{
		"red": {
			Transport: "http", URL: "http://h/mcp", UploadURL: srv.URL + "/upload",
			Deny: []string{"create_issue"}, // update_issue still allowed -> staging is useful
		},
	}}, registry.Options{})
	defer reg.Close()

	req := httptest.NewRequest(http.MethodPost, "/upload/red?filename=x", strings.NewReader("data"))
	res := httptest.NewRecorder()
	Handler(reg, "", 1<<20).ServeHTTP(res, req)
	if res.Code != http.StatusCreated {
		t.Fatalf("status = %d", res.Code)
	}
}

func TestUploadUsesConfiguredTools(t *testing.T) {
	srv, _ := fakeUpstream(t, http.StatusCreated, `{"id":"x"}`)
	cases := []struct {
		name    string
		up      config.Upstream
		allowed bool
	}{
		{"custom tool allowed", config.Upstream{Transport: "http", URL: "http://h/mcp", UploadURL: srv.URL + "/upload", UploadRequiresAny: []string{"write"}, Allow: []string{"write"}}, true},
		{"custom tool denied", config.Upstream{Transport: "http", URL: "http://h/mcp", UploadURL: srv.URL + "/upload", UploadRequiresAny: []string{"write"}, Deny: []string{"write"}}, false},
		{"explicit empty disables", config.Upstream{Transport: "http", URL: "http://h/mcp", UploadURL: srv.URL + "/upload", UploadRequiresAny: []string{}}, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			reg := registry.New(&config.Config{Servers: map[string]config.Upstream{"up": tc.up}}, registry.Options{})
			defer reg.Close()

			req := httptest.NewRequest(http.MethodPost, "/upload/up?filename=x", strings.NewReader("data"))
			res := httptest.NewRecorder()
			Handler(reg, "", 1<<20).ServeHTTP(res, req)
			if tc.allowed && res.Code != http.StatusCreated {
				t.Fatalf("status = %d, want 201", res.Code)
			}
			if !tc.allowed && res.Code != http.StatusForbidden {
				t.Fatalf("status = %d, want 403", res.Code)
			}
		})
	}
}
