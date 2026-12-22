package upload

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/Jnchk/mcp-gateway/internal/config"
	"github.com/Jnchk/mcp-gateway/internal/registry"
)

type fakeClock struct {
	mu sync.Mutex
	t  time.Time
}

func newClock() *fakeClock {
	return &fakeClock{t: time.Date(2026, 12, 22, 10, 0, 0, 0, time.UTC)}
}

func (c *fakeClock) now() time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.t
}

func (c *fakeClock) advance(d time.Duration) {
	c.mu.Lock()
	c.t = c.t.Add(d)
	c.mu.Unlock()
}

func newTestStore(t *testing.T) (*Store, *fakeClock) {
	t.Helper()
	clk := newClock()
	store := NewStore(t.TempDir(), 15*time.Minute)
	store.now = clk.now
	return store, clk
}

func testRegistry(upstreams map[string]config.Upstream) *registry.Registry {
	return registry.New(&config.Config{Servers: upstreams}, registry.Options{
		ConnectTimeout: time.Second,
		CallTimeout:    time.Second,
	})
}

func stage(t *testing.T, store *Store, filename, body string) Staged {
	t.Helper()
	staged, err := store.Save(filename, strings.NewReader(body), 1<<20)
	if err != nil {
		t.Fatal(err)
	}
	return staged
}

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
		_, _ = io.WriteString(w, response)
	}))
	t.Cleanup(srv.Close)
	return srv, rec
}

func TestUploadStoresLocallyWithoutContactingUpstream(t *testing.T) {
	srv, rec := fakeUpstream(t, http.StatusCreated, `{"id":"upstream-id"}`)
	store, clk := newTestStore(t)
	reg := testRegistry(map[string]config.Upstream{
		"red": {
			Transport: "http", URL: "http://unused/mcp",
			UploadURL: srv.URL + "/upload",
		},
	})
	defer reg.Close()

	h := Handler(reg, store, "gw-token", 1<<20)
	req := httptest.NewRequest(http.MethodPost, "/upload/red?filename=report.pdf", strings.NewReader("pdf-bytes"))
	req.Header.Set("Authorization", "Bearer gw-token")
	res := httptest.NewRecorder()
	h.ServeHTTP(res, req)

	if res.Code != http.StatusCreated {
		t.Fatalf("status = %d body = %s", res.Code, res.Body.String())
	}
	var staged Staged
	if err := json.Unmarshal(res.Body.Bytes(), &staged); err != nil {
		t.Fatal(err)
	}
	if !validID(staged.ID) || staged.Filename != "report.pdf" || staged.Size != int64(len("pdf-bytes")) {
		t.Fatalf("staged = %#v", staged)
	}
	if !staged.ExpiresAt.Equal(clk.now().Add(15 * time.Minute)) {
		t.Fatalf("expires_at = %v", staged.ExpiresAt)
	}
	if rec.calls != 0 {
		t.Fatalf("upload contacted upstream %d times", rec.calls)
	}
	stored, data, err := store.Read(staged.ID)
	if err != nil {
		t.Fatal(err)
	}
	if stored.Filename != "report.pdf" || string(data) != "pdf-bytes" {
		t.Fatalf("stored = %#v data=%q", stored, data)
	}
	fi, err := os.Stat(store.Path(staged.ID))
	if err != nil {
		t.Fatal(err)
	}
	if fi.Mode().Perm() != 0o600 {
		t.Fatalf("file mode = %o, want 600", fi.Mode().Perm())
	}
}

func TestUploadValidationsAndPolicyGate(t *testing.T) {
	store, _ := newTestStore(t)
	reg := testRegistry(map[string]config.Upstream{
		"red": {Transport: "http", URL: "http://h/mcp", UploadURL: "http://h/upload"},
		"denied": {
			Transport: "http", URL: "http://h/mcp", UploadURL: "http://h/upload",
			Deny: []string{"create_issue", "update_issue"},
		},
		"local": {
			Transport: "stdio", Command: []string{"/bin/true"},
			Upload: &config.UploadPolicy{Mode: "inline_base64"},
		},
	})
	defer reg.Close()
	h := Handler(reg, store, "gw-token", 4)

	cases := []struct {
		name, method, path, token, body string
		want                            int
	}{
		{"get only", http.MethodGet, "/upload/red?filename=x", "gw-token", "", http.StatusMethodNotAllowed},
		{"missing token", http.MethodPost, "/upload/red?filename=x", "", "x", http.StatusUnauthorized},
		{"wrong token", http.MethodPost, "/upload/red?filename=x", "wrong", "x", http.StatusUnauthorized},
		{"missing server", http.MethodPost, "/upload/?filename=x", "gw-token", "x", http.StatusBadRequest},
		{"unknown server", http.MethodPost, "/upload/nope?filename=x", "gw-token", "x", http.StatusBadRequest},
		{"missing filename", http.MethodPost, "/upload/red", "gw-token", "x", http.StatusBadRequest},
		{"denied tools", http.MethodPost, "/upload/denied?filename=x", "gw-token", "x", http.StatusForbidden},
		{"too large", http.MethodPost, "/upload/red?filename=x", "gw-token", "12345", http.StatusRequestEntityTooLarge},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			req := httptest.NewRequest(tc.method, tc.path, strings.NewReader(tc.body))
			if tc.token != "" {
				req.Header.Set("Authorization", "Bearer "+tc.token)
			}
			res := httptest.NewRecorder()
			h.ServeHTTP(res, req)
			if res.Code != tc.want {
				t.Fatalf("status = %d, want %d, body=%s", res.Code, tc.want, res.Body.String())
			}
		})
	}

	entries, err := os.ReadDir(store.Dir())
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 0 {
		t.Fatalf("failed uploads left %d cache entries", len(entries))
	}

	req := httptest.NewRequest(http.MethodPost, "/upload/local?filename=a.txt", strings.NewReader("data"))
	req.Header.Set("Authorization", "Bearer gw-token")
	res := httptest.NewRecorder()
	h.ServeHTTP(res, req)
	if res.Code != http.StatusCreated {
		t.Fatalf("stdio inline upload = %d %s", res.Code, res.Body.String())
	}
}

func TestUploadExpiryAndCleanup(t *testing.T) {
	store, clk := newTestStore(t)
	first := stage(t, store, "a.txt", "aaa")
	second := stage(t, store, "b.txt", "bbb")

	clk.advance(15 * time.Minute)
	if _, err := store.Lookup(first.ID); !errors.Is(err, ErrExpired) {
		t.Fatalf("expired lookup err = %v", err)
	}
	if _, err := os.Stat(store.Path(first.ID)); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("expired data file still present: %v", err)
	}
	store.Cleanup()
	entries, err := os.ReadDir(store.Dir())
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 0 {
		t.Fatalf("cleanup left %d entries", len(entries))
	}
	if _, err := store.Lookup(second.ID); !errors.Is(err, ErrNotFound) {
		t.Fatalf("second lookup after cleanup err = %v", err)
	}
}

func TestResolveInlineAndLocalModes(t *testing.T) {
	store, clk := newTestStore(t)
	reg := testRegistry(map[string]config.Upstream{
		"b64":   {Transport: "stdio", Command: []string{"/bin/true"}, Upload: &config.UploadPolicy{Mode: "inline_base64"}},
		"text":  {Transport: "stdio", Command: []string{"/bin/true"}, Upload: &config.UploadPolicy{Mode: "inline_text"}},
		"path":  {Transport: "stdio", Command: []string{"/bin/true"}, Upload: &config.UploadPolicy{Mode: "local_path"}},
		"none":  {Transport: "stdio", Command: []string{"/bin/true"}},
		"empty": {Transport: "http", URL: "http://h/mcp"},
	})
	defer reg.Close()
	resolver := NewResolver(store, reg, nil)

	staged := stage(t, store, "report.pdf", "hello world")
	args := map[string]any{
		"attachment": map[string]any{PlaceholderKey: staged.ID},
		"copy":       staged.ID,
		"nested":     []any{staged.ID, "plain", float64(3)},
		"count":      7,
	}
	resolved, err := resolver.Resolve(context.Background(), "b64", args)
	if err != nil {
		t.Fatal(err)
	}
	wantB64 := base64.StdEncoding.EncodeToString([]byte("hello world"))
	if resolved["attachment"] != wantB64 || resolved["copy"] != wantB64 {
		t.Fatalf("base64 resolved = %#v", resolved)
	}
	nested := resolved["nested"].([]any)
	if nested[0] != wantB64 || nested[1] != "plain" || resolved["count"] != 7 {
		t.Fatalf("nested resolved = %#v", resolved)
	}
	if args["copy"] != staged.ID {
		t.Fatal("input arguments were mutated")
	}

	text := stage(t, store, "note.txt", "héllo")
	resolved, err = resolver.Resolve(context.Background(), "text", map[string]any{"body": text.ID})
	if err != nil || resolved["body"] != "héllo" {
		t.Fatalf("inline_text = %#v err=%v", resolved, err)
	}

	local := stage(t, store, "local.bin", "bytes")
	resolved, err = resolver.Resolve(context.Background(), "path", map[string]any{PlaceholderKey: local.ID})
	if err != nil {
		t.Fatal(err)
	}
	if got := resolved[PlaceholderKey]; got != filepath.Join(store.Dir(), local.ID+".bin") {
		t.Fatalf("local_path = %#v", got)
	}
	if _, err := os.Stat(resolved[PlaceholderKey].(string)); err != nil {
		t.Fatal(err)
	}

	if _, err := resolver.Resolve(context.Background(), "none", map[string]any{"x": staged.ID}); err == nil || !strings.Contains(err.Error(), "no upload mode") {
		t.Fatalf("no mode err = %v", err)
	}
	if _, err := resolver.Resolve(context.Background(), "empty", map[string]any{"x": staged.ID}); err == nil || !strings.Contains(err.Error(), "no upload mode") {
		t.Fatalf("empty mode err = %v", err)
	}

	clk.advance(16 * time.Minute)
	if _, err := resolver.Resolve(context.Background(), "path", map[string]any{"x": text.ID}); err == nil || !strings.Contains(err.Error(), "expired") {
		t.Fatalf("expired resolve err = %v", err)
	}
	madeUp := "gwup_000000000000000000000000"
	if _, err := resolver.Resolve(context.Background(), "path", map[string]any{"x": madeUp}); err == nil || !strings.Contains(err.Error(), "not found") {
		t.Fatalf("missing resolve err = %v", err)
	}
	if _, err := resolver.Resolve(context.Background(), "path", map[string]any{"file": map[string]any{PlaceholderKey: 42}}); err == nil {
		t.Fatal("non-string placeholder accepted")
	}
}

func TestResolveInlineTextRejectsInvalidUTF8(t *testing.T) {
	store, _ := newTestStore(t)
	reg := testRegistry(map[string]config.Upstream{
		"text": {Transport: "stdio", Command: []string{"/bin/true"}, Upload: &config.UploadPolicy{Mode: "inline_text"}},
	})
	defer reg.Close()
	staged, err := store.Save("bad.bin", strings.NewReader("\xff\xfe"), 1<<20)
	if err != nil {
		t.Fatal(err)
	}
	_, err = NewResolver(store, reg, nil).Resolve(context.Background(), "text", map[string]any{"x": staged.ID})
	if err == nil || !strings.Contains(err.Error(), "UTF-8") {
		t.Fatalf("err = %v", err)
	}
}

func TestResolveHttpUploadOnCall(t *testing.T) {
	srv, rec := fakeUpstream(t, http.StatusCreated, `{"id":"up-42","filename":"report.pdf"}`)
	store, _ := newTestStore(t)
	reg := testRegistry(map[string]config.Upstream{
		"red": {
			Transport: "http", URL: "http://unused/mcp",
			Upload:  &config.UploadPolicy{Mode: "http_upload", URL: srv.URL + "/upload?tenant=a"},
			Headers: map[string]string{"Authorization": "Bearer upstream-token"},
		},
	})
	defer reg.Close()
	resolver := NewResolver(store, reg, nil)
	staged := stage(t, store, "report.pdf", "pdf-bytes")
	if rec.calls != 0 {
		t.Fatal("staging contacted upstream")
	}

	resolved, err := resolver.Resolve(context.Background(), "red", map[string]any{
		"attachment": map[string]any{PlaceholderKey: staged.ID},
		"legacy":     staged.ID,
	})
	if err != nil {
		t.Fatal(err)
	}
	if resolved["attachment"] != "up-42" || resolved["legacy"] != "up-42" {
		t.Fatalf("resolved = %#v", resolved)
	}
	if rec.calls != 2 {
		t.Fatalf("upstream calls = %d, want 2", rec.calls)
	}
	if rec.method != http.MethodPost || rec.path != "/upload" || rec.query != "report.pdf" {
		t.Fatalf("request = %+v", rec)
	}
	if !strings.Contains(rec.rawQuery, "tenant=a") {
		t.Fatalf("raw query = %q", rec.rawQuery)
	}
	if rec.auth != "Bearer upstream-token" || rec.contentType != "application/octet-stream" || rec.body != "pdf-bytes" {
		t.Fatalf("request headers/body = %+v", rec)
	}
}

func TestResolveHttpUploadUsesLegacyUploadURL(t *testing.T) {
	srv, rec := fakeUpstream(t, http.StatusCreated, `{"id":"legacy-id"}`)
	store, _ := newTestStore(t)
	reg := testRegistry(map[string]config.Upstream{
		"red": {Transport: "http", URL: "http://unused/mcp", UploadURL: srv.URL + "/upload"},
	})
	defer reg.Close()
	staged := stage(t, store, "a.txt", "data")
	resolved, err := NewResolver(store, reg, nil).Resolve(context.Background(), "red", map[string]any{"id": staged.ID})
	if err != nil || resolved["id"] != "legacy-id" || rec.calls != 1 {
		t.Fatalf("resolved=%#v err=%v calls=%d", resolved, err, rec.calls)
	}
}

func TestResolveHttpUploadErrors(t *testing.T) {
	store, _ := newTestStore(t)
	staged := stage(t, store, "a.txt", "data")

	cases := []struct {
		name   string
		status int
		body   string
		want   string
	}{
		{"upstream 422", http.StatusUnprocessableEntity, `{"errors":["File is too big"]}`, "HTTP 422"},
		{"missing id", http.StatusCreated, `{"filename":"a.txt"}`, "no id"},
		{"malformed json", http.StatusCreated, `not json`, "no id"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			srv, _ := fakeUpstream(t, tc.status, tc.body)
			reg := testRegistry(map[string]config.Upstream{
				"red": {Transport: "http", URL: "http://unused/mcp", UploadURL: srv.URL + "/upload"},
			})
			defer reg.Close()
			_, err := NewResolver(store, reg, nil).Resolve(context.Background(), "red", map[string]any{"id": staged.ID})
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("err = %v, want substring %q", err, tc.want)
			}
		})
	}
}
