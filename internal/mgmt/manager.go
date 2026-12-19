// Package mgmt owns hot-reloaded configuration, file watching and the
// management HTTP API (status, config/upstreams CRUD, reload, SSE events).
package mgmt

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"sync"
	"time"

	"github.com/Jnchk/mcp-gateway/internal/config"
	"github.com/Jnchk/mcp-gateway/internal/registry"
)

type Options struct {
	WatchInterval time.Duration
	Logger        *slog.Logger
	Now           func() time.Time
}

// Event is the payload pushed over GET /api/v1/events (SSE).
type Event struct {
	Type            string         `json:"type"`
	Time            time.Time      `json:"time"`
	ConfigRev       uint64         `json:"config_rev"`
	Error           string         `json:"error,omitempty"`
	RestartRequired bool           `json:"restart_required,omitempty"`
	Changes         *registry.Diff `json:"changes,omitempty"`
}

// State is the reload metadata common to management responses.
type State struct {
	ConfigRev       uint64  `json:"config_rev"`
	ReloadError     *string `json:"reload_error"`
	RestartRequired bool    `json:"restart_required"`
}

// ConflictError means If-Match did not match the current config_rev.
type ConflictError struct {
	Current uint64
}

func (e *ConflictError) Error() string {
	return fmt.Sprintf("config_rev conflict: current revision is %d", e.Current)
}

// ValidationError means the proposed config failed parsing or validation.
type ValidationError struct {
	Err error
}

func (e *ValidationError) Error() string { return e.Err.Error() }
func (e *ValidationError) Unwrap() error { return e.Err }

var ErrNotFound = errors.New("upstream not found")

type Manager struct {
	path    string
	reg     *registry.Registry
	logger  *slog.Logger
	now     func() time.Time
	watchIv time.Duration

	reloadMu sync.Mutex // serialises file reads/writes and apply

	mu        sync.Mutex
	raw       []byte
	rawHash   [32]byte
	seenHash  [32]byte
	cfg       *config.Config
	startCfg  *config.Config
	rev       uint64
	reloadErr string

	subsMu sync.Mutex
	subs   map[chan Event]struct{}
}

// New creates a manager for a config file whose current contents were already
// parsed into initial and are in use by reg.
func New(path string, initial *config.Config, initialRaw []byte, reg *registry.Registry, opts Options) *Manager {
	if opts.Logger == nil {
		opts.Logger = slog.Default()
	}
	if opts.Now == nil {
		opts.Now = time.Now
	}
	if opts.WatchInterval <= 0 {
		opts.WatchInterval = 500 * time.Millisecond
	}
	raw := append([]byte(nil), initialRaw...)
	sum := sha256.Sum256(raw)
	return &Manager{
		path:     path,
		reg:      reg,
		logger:   opts.Logger,
		now:      opts.Now,
		watchIv:  opts.WatchInterval,
		raw:      raw,
		rawHash:  sum,
		seenHash: sum,
		cfg:      initial,
		startCfg: initial,
		rev:      1,
		subs:     map[chan Event]struct{}{},
	}
}

// Start watches the config file until ctx is cancelled.
func (m *Manager) Start(ctx context.Context) {
	go func() {
		t := time.NewTicker(m.watchIv)
		defer t.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-t.C:
				m.checkFile()
			}
		}
	}()
}

// Registry exposes the registry so the HTTP layer can probe upstreams.
func (m *Manager) Registry() *registry.Registry { return m.reg }

func processFieldsEqual(a, b *config.Config) bool {
	if a == nil || b == nil {
		return a == b
	}
	fa, fb := *a, *b
	fa.Servers, fb.Servers = nil, nil
	return reflect.DeepEqual(fa, fb)
}

func (m *Manager) stateLocked() State {
	s := State{
		ConfigRev:       m.rev,
		RestartRequired: !processFieldsEqual(m.startCfg, m.cfg),
	}
	if m.reloadErr != "" {
		e := m.reloadErr
		s.ReloadError = &e
	}
	return s
}

// State returns the current reload metadata.
func (m *Manager) State() State {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.stateLocked()
}

// RawConfig returns the accepted raw config JSON and its state. The raw bytes
// keep ${ENV} placeholders (secrets are not expanded in the file).
func (m *Manager) RawConfig() ([]byte, State) {
	m.mu.Lock()
	defer m.mu.Unlock()
	return append([]byte(nil), m.raw...), m.stateLocked()
}

func (m *Manager) checkFile() {
	data, err := os.ReadFile(m.path)
	if err != nil {
		m.noteReadError(err)
		return
	}
	m.reloadMu.Lock()
	defer m.reloadMu.Unlock()
	sum := sha256.Sum256(data)
	m.mu.Lock()
	seen := m.seenHash
	m.mu.Unlock()
	if sum == seen {
		return
	}
	if err := m.applyLocked(data, sum); err != nil {
		m.logger.Warn("config reload failed", "err", err)
	}
}

func (m *Manager) noteReadError(err error) {
	m.reloadMu.Lock()
	defer m.reloadMu.Unlock()
	msg := "read config: " + err.Error()
	m.mu.Lock()
	changed := msg != m.reloadErr
	m.reloadErr = msg
	m.seenHash = [32]byte{}
	rev := m.rev
	m.mu.Unlock()
	if changed {
		m.logger.Warn("config reload failed", "err", msg)
		m.publish(Event{Type: "config.reload_failed", Time: m.now(), ConfigRev: rev, Error: msg})
	}
}

func (m *Manager) applyLocked(data []byte, sum [32]byte) error {
	parsed, err := config.Parse(data)
	if err != nil {
		msg := err.Error()
		m.mu.Lock()
		m.seenHash = sum
		m.reloadErr = msg
		rev := m.rev
		m.mu.Unlock()
		m.publish(Event{Type: "config.reload_failed", Time: m.now(), ConfigRev: rev, Error: msg})
		return err
	}
	m.acceptLocked(data, sum, parsed)
	return nil
}

func (m *Manager) acceptLocked(data []byte, sum [32]byte, parsed *config.Config) State {
	diff := m.reg.Update(parsed)
	m.mu.Lock()
	m.raw = append([]byte(nil), data...)
	m.rawHash = sum
	m.seenHash = sum
	m.cfg = parsed
	m.rev++
	m.reloadErr = ""
	state := m.stateLocked()
	m.mu.Unlock()
	m.logger.Info("config reloaded",
		"rev", state.ConfigRev,
		"added", diff.Added,
		"changed", diff.Changed,
		"removed", diff.Removed,
		"restart_required", state.RestartRequired,
	)
	m.publish(Event{
		Type:            "config.reloaded",
		Time:            m.now(),
		ConfigRev:       state.ConfigRev,
		RestartRequired: state.RestartRequired,
		Changes:         &diff,
	})
	return state
}

// Reload re-reads the config file immediately. A parse/validation failure
// keeps the old config active, records reload_error and emits an event.
func (m *Manager) Reload() error {
	data, err := os.ReadFile(m.path)
	if err != nil {
		m.noteReadError(err)
		return err
	}
	m.reloadMu.Lock()
	defer m.reloadMu.Unlock()
	sum := sha256.Sum256(data)
	m.mu.Lock()
	same := sum == m.rawHash && m.reloadErr == ""
	m.mu.Unlock()
	if same {
		return nil
	}
	return m.applyLocked(data, sum)
}

// ReplaceConfig validates and atomically writes a full config JSON document.
func (m *Manager) ReplaceConfig(data []byte, ifMatch *uint64) (State, error) {
	data = append(bytes.TrimSpace(data), '\n')
	m.reloadMu.Lock()
	defer m.reloadMu.Unlock()
	m.mu.Lock()
	if ifMatch != nil && *ifMatch != m.rev {
		cur := m.rev
		m.mu.Unlock()
		return State{}, &ConflictError{Current: cur}
	}
	m.mu.Unlock()
	parsed, err := config.Parse(data)
	if err != nil {
		return State{}, &ValidationError{Err: err}
	}
	if err := m.writeConfigLocked(data); err != nil {
		return State{}, err
	}
	return m.acceptLocked(data, sha256.Sum256(data), parsed), nil
}

// MutateUpstream upserts one upstream in the raw config document.
func (m *Manager) UpdateUpstream(name string, rawUpstream []byte, ifMatch *uint64) (State, error) {
	return m.mutate(func(doc map[string]any) error {
		var up any
		if err := decodeUseNumber(rawUpstream, &up); err != nil {
			return &ValidationError{Err: fmt.Errorf("upstream %q: %w", name, err)}
		}
		obj, ok := up.(map[string]any)
		if !ok {
			return &ValidationError{Err: fmt.Errorf("upstream %q config must be a JSON object", name)}
		}
		servers, ok := doc["servers"].(map[string]any)
		if !ok || servers == nil {
			servers = map[string]any{}
			doc["servers"] = servers
		}
		servers[name] = obj
		return nil
	}, ifMatch)
}

// DeleteUpstream removes one upstream from the raw config document.
func (m *Manager) DeleteUpstream(name string, ifMatch *uint64) (State, error) {
	return m.mutate(func(doc map[string]any) error {
		servers, ok := doc["servers"].(map[string]any)
		if !ok {
			return ErrNotFound
		}
		if _, ok := servers[name]; !ok {
			return ErrNotFound
		}
		delete(servers, name)
		return nil
	}, ifMatch)
}

func (m *Manager) mutate(fn func(doc map[string]any) error, ifMatch *uint64) (State, error) {
	m.reloadMu.Lock()
	defer m.reloadMu.Unlock()
	m.mu.Lock()
	if ifMatch != nil && *ifMatch != m.rev {
		cur := m.rev
		m.mu.Unlock()
		return State{}, &ConflictError{Current: cur}
	}
	raw := append([]byte(nil), m.raw...)
	m.mu.Unlock()

	var doc map[string]any
	if err := decodeUseNumber(raw, &doc); err != nil || doc == nil {
		if err == nil {
			err = fmt.Errorf("config root must be a JSON object")
		}
		return State{}, &ValidationError{Err: err}
	}
	if err := fn(doc); err != nil {
		return State{}, err
	}
	data, err := json.MarshalIndent(doc, "", "  ")
	if err != nil {
		return State{}, &ValidationError{Err: err}
	}
	data = append(data, '\n')
	parsed, err := config.Parse(data)
	if err != nil {
		return State{}, &ValidationError{Err: err}
	}
	if err := m.writeConfigLocked(data); err != nil {
		return State{}, err
	}
	return m.acceptLocked(data, sha256.Sum256(data), parsed), nil
}

func decodeUseNumber(data []byte, v any) error {
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.UseNumber()
	if err := dec.Decode(v); err != nil {
		return err
	}
	return nil
}

func (m *Manager) writeConfigLocked(data []byte) error {
	mode := os.FileMode(0o600)
	if st, err := os.Stat(m.path); err == nil {
		mode = st.Mode().Perm()
	}
	return writeAtomic(m.path, data, mode)
}

func writeAtomic(path string, data []byte, mode os.FileMode) error {
	dir := filepath.Dir(path)
	f, err := os.CreateTemp(dir, ".config-*.tmp")
	if err != nil {
		return err
	}
	tmp := f.Name()
	defer os.Remove(tmp)
	if _, err := f.Write(data); err != nil {
		f.Close()
		return err
	}
	if err := f.Chmod(mode); err != nil {
		f.Close()
		return err
	}
	if err := f.Sync(); err != nil {
		f.Close()
		return err
	}
	if err := f.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmp, path); err != nil {
		return err
	}
	if d, err := os.Open(dir); err == nil {
		_ = d.Sync()
		_ = d.Close()
	}
	return nil
}

// Subscribe registers an SSE listener. The returned cancel function must be
// called when the client disconnects.
func (m *Manager) Subscribe() (<-chan Event, func()) {
	ch := make(chan Event, 16)
	m.subsMu.Lock()
	m.subs[ch] = struct{}{}
	m.subsMu.Unlock()
	var once sync.Once
	cancel := func() {
		once.Do(func() {
			m.subsMu.Lock()
			if _, ok := m.subs[ch]; ok {
				delete(m.subs, ch)
				close(ch)
			}
			m.subsMu.Unlock()
		})
	}
	return ch, cancel
}

func (m *Manager) publish(ev Event) {
	m.subsMu.Lock()
	defer m.subsMu.Unlock()
	for ch := range m.subs {
		select {
		case ch <- ev:
		default: // slow subscriber: drop; it can re-fetch /api/v1/status
		}
	}
}

// SortedNames is a small helper shared with the HTTP layer.
func sortedKeys[T any](m map[string]T) []string {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}
