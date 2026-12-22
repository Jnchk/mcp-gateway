package upload

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/Jnchk/mcp-gateway/internal/config"
	"github.com/Jnchk/mcp-gateway/internal/registry"
)

// PlaceholderKey marks a staged upload inside a tool arguments object:
// {"$gateway_upload": "gwup_..."}. Bare staged ids in string arguments are
// also resolved for compatibility with existing skills.
const PlaceholderKey = "$gateway_upload"

// Resolver turns gateway upload references into values the upstream accepts.
type Resolver struct {
	store  *Store
	reg    *registry.Registry
	client *http.Client
}

func NewResolver(store *Store, reg *registry.Registry, client *http.Client) *Resolver {
	if client == nil {
		client = &http.Client{Timeout: 60 * time.Second}
	}
	return &Resolver{store: store, reg: reg, client: client}
}

// Resolve walks arguments recursively and replaces staged upload references.
func (r *Resolver) Resolve(ctx context.Context, server string, args map[string]any) (map[string]any, error) {
	if len(args) == 0 {
		return args, nil
	}
	out := make(map[string]any, len(args))
	for key, value := range args {
		resolved, err := r.resolveValue(ctx, server, value)
		if err != nil {
			return nil, err
		}
		out[key] = resolved
	}
	return out, nil
}

func (r *Resolver) resolveValue(ctx context.Context, server string, value any) (any, error) {
	switch v := value.(type) {
	case map[string]any:
		if raw, ok := v[PlaceholderKey]; ok && len(v) == 1 {
			id, ok := raw.(string)
			if !ok || id == "" {
				return nil, fmt.Errorf("%s must be a non-empty upload id", PlaceholderKey)
			}
			return r.resolveID(ctx, server, id)
		}
		out := make(map[string]any, len(v))
		for key, item := range v {
			resolved, err := r.resolveValue(ctx, server, item)
			if err != nil {
				return nil, err
			}
			out[key] = resolved
		}
		return out, nil
	case []any:
		out := make([]any, len(v))
		for i, item := range v {
			resolved, err := r.resolveValue(ctx, server, item)
			if err != nil {
				return nil, err
			}
			out[i] = resolved
		}
		return out, nil
	case string:
		if validID(v) {
			return r.resolveID(ctx, server, v)
		}
		return v, nil
	default:
		return value, nil
	}
}

func (r *Resolver) resolveID(ctx context.Context, server, id string) (any, error) {
	staged, err := r.store.Lookup(id)
	if err != nil {
		switch {
		case errors.Is(err, ErrExpired):
			return nil, fmt.Errorf("upload %s has expired; upload the file again", id)
		case errors.Is(err, ErrNotFound):
			return nil, fmt.Errorf("upload %s was not found; upload the file again", id)
		default:
			return nil, fmt.Errorf("upload %s: %w", id, err)
		}
	}
	upstream, ok := r.reg.Upstream(server)
	if !ok {
		return nil, fmt.Errorf("unknown server %q", server)
	}
	mode, target := upstream.EffectiveUpload()
	switch mode {
	case "http_upload":
		return r.httpUpload(ctx, server, upstream, target, staged)
	case "inline_base64":
		_, data, err := r.store.Read(id)
		if err != nil {
			return nil, fmt.Errorf("upload %s: %w", id, err)
		}
		return base64.StdEncoding.EncodeToString(data), nil
	case "inline_text":
		_, data, err := r.store.Read(id)
		if err != nil {
			return nil, fmt.Errorf("upload %s: %w", id, err)
		}
		if !utf8.Valid(data) {
			return nil, fmt.Errorf("upload %s is not valid UTF-8 for inline_text", id)
		}
		return string(data), nil
	case "local_path":
		path, err := filepath.Abs(r.store.Path(id))
		if err != nil {
			return nil, fmt.Errorf("upload %s path: %w", id, err)
		}
		return path, nil
	case "":
		return nil, fmt.Errorf("server %q has no upload mode configured", server)
	default:
		return nil, fmt.Errorf("server %q has unsupported upload mode %q", server, mode)
	}
}

func (r *Resolver) httpUpload(
	ctx context.Context,
	server string,
	upstream config.Upstream,
	target string,
	staged Staged,
) (any, error) {
	f, err := os.Open(r.store.Path(staged.ID))
	if err != nil {
		return nil, fmt.Errorf("upload %s: %w", staged.ID, err)
	}
	defer f.Close()
	u, err := url.Parse(target)
	if err != nil {
		return nil, fmt.Errorf("server %q invalid upload url: %w", server, err)
	}
	q := u.Query()
	q.Set("filename", staged.Filename)
	u.RawQuery = q.Encode()
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, u.String(), f)
	if err != nil {
		return nil, fmt.Errorf("server %q upload request: %w", server, err)
	}
	req.ContentLength = staged.Size
	req.Header.Set("Content-Type", "application/octet-stream")
	req.Header.Set("Accept", "application/json")
	for key, value := range upstream.Headers {
		req.Header.Set(key, value)
	}
	resp, err := r.client.Do(req)
	if err != nil {
		return nil, fmt.Errorf("upstream %q upload: %w", server, err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return nil, fmt.Errorf("upstream %q upload response: %w", server, err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		text := strings.TrimSpace(string(body))
		if len(text) > 300 {
			text = text[:300] + "…"
		}
		if text == "" {
			text = http.StatusText(resp.StatusCode)
		}
		return nil, fmt.Errorf("upstream %q upload: HTTP %d: %s", server, resp.StatusCode, text)
	}
	var payload struct {
		ID any `json:"id"`
	}
	if err := json.Unmarshal(body, &payload); err != nil || payload.ID == nil {
		text := strings.TrimSpace(string(body))
		if len(text) > 200 {
			text = text[:200] + "…"
		}
		return nil, fmt.Errorf("upstream %q upload: response has no id: %s", server, text)
	}
	return payload.ID, nil
}
