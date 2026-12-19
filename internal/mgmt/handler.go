package mgmt

import (
	"crypto/subtle"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/Jnchk/mcp-gateway/internal/status"
)

const maxConfigBody = 1 << 20

// Handler serves the management API under /api/v1/ and requires token.
func Handler(m *Manager, token string) http.Handler {
	h := &handler{m: m}
	mux := http.NewServeMux()
	mux.HandleFunc("GET /api/v1/status", h.getStatus)
	mux.HandleFunc("GET /api/v1/config", h.getConfig)
	mux.HandleFunc("PUT /api/v1/config", h.putConfig)
	mux.HandleFunc("GET /api/v1/upstreams", h.listUpstreams)
	mux.HandleFunc("PUT /api/v1/upstreams/{name}", h.putUpstream)
	mux.HandleFunc("DELETE /api/v1/upstreams/{name}", h.deleteUpstream)
	mux.HandleFunc("POST /api/v1/upstreams/{name}/probe", h.probeUpstream)
	mux.HandleFunc("POST /api/v1/reload", h.reload)
	mux.HandleFunc("GET /api/v1/events", h.events)
	return withAdminToken(token, mux)
}

type handler struct {
	m *Manager
}

func withAdminToken(token string, next http.Handler) http.Handler {
	if token == "" {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			writeError(w, http.StatusNotFound, "management API disabled")
		})
	}
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		got := r.Header.Get("Authorization")
		if len(got) > 7 && got[:7] == "Bearer " {
			got = got[7:]
		}
		if subtle.ConstantTimeCompare([]byte(got), []byte(token)) != 1 {
			writeError(w, http.StatusUnauthorized, "unauthorized")
			return
		}
		next.ServeHTTP(w, r)
	})
}

func writeJSON(w http.ResponseWriter, code int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(code)
	_ = json.NewEncoder(w).Encode(v)
}

func writeError(w http.ResponseWriter, code int, msg string) {
	writeJSON(w, code, map[string]string{"error": msg})
}

func (h *handler) writeErr(w http.ResponseWriter, err error) {
	var conflict *ConflictError
	if errors.As(err, &conflict) {
		writeJSON(w, http.StatusConflict, struct {
			Error     string `json:"error"`
			ConfigRev uint64 `json:"config_rev"`
		}{conflict.Error(), conflict.Current})
		return
	}
	var validation *ValidationError
	if errors.As(err, &validation) {
		writeError(w, http.StatusUnprocessableEntity, validation.Error())
		return
	}
	if errors.Is(err, ErrNotFound) {
		writeError(w, http.StatusNotFound, err.Error())
		return
	}
	writeError(w, http.StatusInternalServerError, err.Error())
}

func parseIfMatch(r *http.Request) (*uint64, error) {
	raw := strings.TrimSpace(r.Header.Get("If-Match"))
	if raw == "" || raw == "*" {
		return nil, nil
	}
	raw = strings.Trim(raw, "\"")
	rev, err := strconv.ParseUint(raw, 10, 64)
	if err != nil {
		return nil, fmt.Errorf("invalid If-Match header %q", r.Header.Get("If-Match"))
	}
	return &rev, nil
}

func readBody(w http.ResponseWriter, r *http.Request) ([]byte, error) {
	r.Body = http.MaxBytesReader(w, r.Body, maxConfigBody)
	data, err := io.ReadAll(r.Body)
	if err != nil {
		var maxErr *http.MaxBytesError
		if errors.As(err, &maxErr) {
			return nil, &ValidationError{Err: fmt.Errorf("request body exceeds %d bytes", maxConfigBody)}
		}
		return nil, err
	}
	return data, nil
}

type statusResponse struct {
	GeneratedAt     time.Time       `json:"generated_at"`
	ConfigRev       uint64          `json:"config_rev"`
	ReloadError     *string         `json:"reload_error"`
	RestartRequired bool            `json:"restart_required"`
	Servers         []status.Server `json:"servers"`
}

func (h *handler) getStatus(w http.ResponseWriter, r *http.Request) {
	doc := status.Build(h.m.Registry())
	state := h.m.State()
	writeJSON(w, http.StatusOK, statusResponse{
		GeneratedAt:     doc.GeneratedAt,
		ConfigRev:       state.ConfigRev,
		ReloadError:     state.ReloadError,
		RestartRequired: state.RestartRequired,
		Servers:         doc.Servers,
	})
}

func (h *handler) getConfig(w http.ResponseWriter, r *http.Request) {
	raw, state := h.m.RawConfig()
	writeJSON(w, http.StatusOK, struct {
		State
		Config json.RawMessage `json:"config"`
	}{state, json.RawMessage(raw)})
}

func (h *handler) putConfig(w http.ResponseWriter, r *http.Request) {
	ifMatch, err := parseIfMatch(r)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	data, err := readBody(w, r)
	if err != nil {
		h.writeErr(w, err)
		return
	}
	state, err := h.m.ReplaceConfig(data, ifMatch)
	if err != nil {
		h.writeErr(w, err)
		return
	}
	writeJSON(w, http.StatusOK, state)
}

type upstreamItem struct {
	Name   string          `json:"name"`
	Config json.RawMessage `json:"config"`
	Status status.Server   `json:"status"`
}

func (h *handler) listUpstreams(w http.ResponseWriter, r *http.Request) {
	raw, state := h.m.RawConfig()
	var doc struct {
		Servers map[string]json.RawMessage `json:"servers"`
	}
	_ = json.Unmarshal(raw, &doc)
	statusByName := map[string]status.Server{}
	for _, s := range status.Build(h.m.Registry()).Servers {
		statusByName[s.Name] = s
	}
	names := h.m.Registry().Names()
	items := make([]upstreamItem, 0, len(names))
	for _, name := range names {
		items = append(items, upstreamItem{
			Name:   name,
			Config: doc.Servers[name],
			Status: statusByName[name],
		})
	}
	writeJSON(w, http.StatusOK, struct {
		State
		Upstreams []upstreamItem `json:"upstreams"`
	}{state, items})
}

func (h *handler) putUpstream(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")
	if name == "" {
		writeError(w, http.StatusBadRequest, "upstream name is required")
		return
	}
	ifMatch, err := parseIfMatch(r)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	data, err := readBody(w, r)
	if err != nil {
		h.writeErr(w, err)
		return
	}
	state, err := h.m.UpdateUpstream(name, data, ifMatch)
	if err != nil {
		h.writeErr(w, err)
		return
	}
	writeJSON(w, http.StatusOK, state)
}

func (h *handler) deleteUpstream(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")
	ifMatch, err := parseIfMatch(r)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	state, err := h.m.DeleteUpstream(name, ifMatch)
	if err != nil {
		h.writeErr(w, err)
		return
	}
	writeJSON(w, http.StatusOK, state)
}

func (h *handler) reload(w http.ResponseWriter, r *http.Request) {
	if err := h.m.Reload(); err != nil {
		state := h.m.State()
		writeJSON(w, http.StatusUnprocessableEntity, struct {
			State
			Error string `json:"error"`
		}{state, err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, h.m.State())
}

func (h *handler) probeUpstream(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")
	reg := h.m.Registry()
	if !reg.HasServer(name) {
		writeError(w, http.StatusNotFound, fmt.Sprintf("unknown server %q", name))
		return
	}
	tools, err := reg.Probe(r.Context(), name)
	if err != nil {
		writeError(w, http.StatusBadGateway, err.Error())
		return
	}
	var st status.Server
	for _, s := range status.Build(reg).Servers {
		if s.Name == name {
			st = s
			break
		}
	}
	writeJSON(w, http.StatusOK, struct {
		Name   string        `json:"name"`
		Tools  int           `json:"tools"`
		Status status.Server `json:"status"`
	}{name, len(tools), st})
}

func (h *handler) events(w http.ResponseWriter, r *http.Request) {
	flusher, ok := w.(http.Flusher)
	if !ok {
		writeError(w, http.StatusInternalServerError, "streaming unsupported")
		return
	}
	// Subscribe before announcing ": connected" so a client that reacts to the
	// greeting cannot race ahead of the subscription.
	ch, cancel := h.m.Subscribe()
	defer cancel()

	hdr := w.Header()
	hdr.Set("Content-Type", "text/event-stream")
	hdr.Set("Cache-Control", "no-cache")
	hdr.Set("Connection", "keep-alive")
	hdr.Set("X-Accel-Buffering", "no")
	w.WriteHeader(http.StatusOK)
	fmt.Fprint(w, ": connected\n\n")
	flusher.Flush()

	ping := time.NewTicker(15 * time.Second)
	defer ping.Stop()
	for {
		select {
		case <-r.Context().Done():
			return
		case ev, ok := <-ch:
			if !ok {
				return
			}
			data, err := json.Marshal(ev)
			if err != nil {
				continue
			}
			fmt.Fprintf(w, "event: %s\ndata: %s\n\n", ev.Type, data)
			flusher.Flush()
		case <-ping.C:
			fmt.Fprint(w, ": ping\n\n")
			flusher.Flush()
		}
	}
}
