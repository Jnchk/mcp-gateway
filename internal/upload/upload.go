// Package upload owns gateway-local staging, the /upload/<server> route and
// resolving staged files into upstream tool arguments on demand.
package upload

import (
	"crypto/subtle"
	"encoding/json"
	"errors"
	"net/http"
	"strings"

	"github.com/Jnchk/mcp-gateway/internal/registry"
)

// Handler serves POST /upload/<server>?filename=<name>. It stores the file
// in the gateway cache without contacting the upstream.
func Handler(reg *registry.Registry, store *Store, token string, maxBytes int64) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost {
			http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
			return
		}
		if !authorized(r, token) {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}

		name := strings.TrimPrefix(r.URL.Path, "/upload/")
		if name == "" || strings.Contains(name, "/") {
			http.Error(w, "usage: POST /upload/<server>?filename=<name>", http.StatusBadRequest)
			return
		}
		upstream, ok := reg.Upstream(name)
		if !ok {
			http.Error(w, "unknown server "+name, http.StatusBadRequest)
			return
		}
		if mode, _ := upstream.EffectiveUpload(); mode == "" {
			http.Error(w, "server "+name+" does not support uploads (set upload.mode or upload_url)", http.StatusBadRequest)
			return
		}
		allowed := false
		for _, tool := range upstream.UploadRequiresAny {
			if reg.Allowed(name, tool) {
				allowed = true
				break
			}
		}
		if !allowed {
			http.Error(w, "server "+name+" allows none of "+strings.Join(upstream.UploadRequiresAny, ", ")+", so uploads are disabled for it", http.StatusForbidden)
			return
		}
		filename := r.URL.Query().Get("filename")
		if filename == "" {
			http.Error(w, "filename is required", http.StatusBadRequest)
			return
		}

		staged, err := store.Save(filename, r.Body, maxBytes)
		if err != nil {
			if errors.Is(err, ErrTooLarge) {
				http.Error(w, err.Error(), http.StatusRequestEntityTooLarge)
				return
			}
			http.Error(w, "saving upload: "+err.Error(), http.StatusInternalServerError)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		w.Header().Set("Cache-Control", "no-store")
		w.WriteHeader(http.StatusCreated)
		_ = json.NewEncoder(w).Encode(staged)
	})
}

func authorized(r *http.Request, token string) bool {
	if token == "" {
		return true
	}
	got := r.Header.Get("Authorization")
	if len(got) > 7 && got[:7] == "Bearer " {
		got = got[7:]
	}
	return subtle.ConstantTimeCompare([]byte(got), []byte(token)) == 1
}
