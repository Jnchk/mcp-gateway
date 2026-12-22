package upload

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"
)

const (
	idPrefix       = "gwup_"
	defaultTTL     = 15 * time.Minute
	cleanupEvery   = time.Minute
	metadataSuffix = ".json"
	dataSuffix     = ".bin"
)

var (
	ErrTooLarge = errors.New("file exceeds the gateway upload limit")
	ErrNotFound = errors.New("upload not found")
	ErrExpired  = errors.New("upload expired")
)

// Staged is the metadata returned by POST /upload/<server>.
type Staged struct {
	ID        string    `json:"id"`
	Filename  string    `json:"filename"`
	Size      int64     `json:"size"`
	ExpiresAt time.Time `json:"expires_at"`
}

// Store keeps uploaded files in a gateway-owned cache directory.
type Store struct {
	dir string
	ttl time.Duration
	now func() time.Time
}

// DefaultDir returns the per-user gateway upload cache directory.
func DefaultDir() (string, error) {
	base, err := os.UserCacheDir()
	if err != nil {
		return "", fmt.Errorf("resolve cache directory: %w", err)
	}
	return filepath.Join(base, "mcp-gateway", "uploads"), nil
}

func NewStore(dir string, ttl time.Duration) *Store {
	if ttl <= 0 {
		ttl = defaultTTL
	}
	return &Store{dir: dir, ttl: ttl, now: time.Now}
}

func (s *Store) Dir() string { return s.dir }

func (s *Store) Path(id string) string {
	return filepath.Join(s.dir, id+dataSuffix)
}

// Start runs periodic expiry cleanup until ctx is cancelled.
func (s *Store) Start(ctx context.Context) {
	go func() {
		t := time.NewTicker(cleanupEvery)
		defer t.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-t.C:
				s.Cleanup()
			}
		}
	}()
}

// Save streams body to a private cache file and stamps metadata with a TTL.
func (s *Store) Save(filename string, body io.Reader, maxBytes int64) (Staged, error) {
	if strings.TrimSpace(filename) == "" {
		return Staged{}, errors.New("filename is required")
	}
	if err := os.MkdirAll(s.dir, 0o700); err != nil {
		return Staged{}, err
	}
	id, err := newID()
	if err != nil {
		return Staged{}, err
	}
	tmp, err := os.CreateTemp(s.dir, ".upload-*")
	if err != nil {
		return Staged{}, err
	}
	tmpName := tmp.Name()
	keep := false
	defer func() {
		_ = tmp.Close()
		if !keep {
			_ = os.Remove(tmpName)
		}
	}()
	n, err := io.Copy(tmp, io.LimitReader(body, maxBytes+1))
	if err != nil {
		return Staged{}, err
	}
	if n > maxBytes {
		return Staged{}, ErrTooLarge
	}
	if err := tmp.Sync(); err != nil {
		return Staged{}, err
	}
	if err := tmp.Close(); err != nil {
		return Staged{}, err
	}
	if err := os.Chmod(tmpName, 0o600); err != nil {
		return Staged{}, err
	}
	dataPath := s.Path(id)
	if err := os.Rename(tmpName, dataPath); err != nil {
		return Staged{}, err
	}
	keep = true

	staged := Staged{
		ID:        id,
		Filename:  filename,
		Size:      n,
		ExpiresAt: s.now().Add(s.ttl),
	}
	meta, err := json.Marshal(staged)
	if err != nil {
		_ = os.Remove(dataPath)
		return Staged{}, err
	}
	if err := writeAtomic(s.dir, id+metadataSuffix, meta); err != nil {
		_ = os.Remove(dataPath)
		return Staged{}, err
	}
	return staged, nil
}

// Lookup returns metadata for a live staged upload, lazily deleting expired ones.
func (s *Store) Lookup(id string) (Staged, error) {
	if !validID(id) {
		return Staged{}, ErrNotFound
	}
	metaPath := filepath.Join(s.dir, id+metadataSuffix)
	raw, err := os.ReadFile(metaPath)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return Staged{}, ErrNotFound
		}
		return Staged{}, err
	}
	var staged Staged
	if err := json.Unmarshal(raw, &staged); err != nil {
		return Staged{}, ErrNotFound
	}
	if _, err := os.Stat(s.Path(id)); err != nil {
		return Staged{}, ErrNotFound
	}
	if !s.now().Before(staged.ExpiresAt) {
		_ = os.Remove(metaPath)
		_ = os.Remove(s.Path(id))
		return Staged{}, ErrExpired
	}
	return staged, nil
}

// Read returns metadata and bytes for a live staged upload.
func (s *Store) Read(id string) (Staged, []byte, error) {
	staged, err := s.Lookup(id)
	if err != nil {
		return Staged{}, nil, err
	}
	data, err := os.ReadFile(s.Path(id))
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return Staged{}, nil, ErrNotFound
		}
		return Staged{}, nil, err
	}
	return staged, data, nil
}

// Cleanup removes expired and orphaned files.
func (s *Store) Cleanup() {
	entries, err := os.ReadDir(s.dir)
	if err != nil {
		return
	}
	now := s.now()
	for _, entry := range entries {
		name := entry.Name()
		if strings.HasPrefix(name, ".") {
			continue
		}
		if strings.HasSuffix(name, metadataSuffix) {
			id := strings.TrimSuffix(name, metadataSuffix)
			metaPath := filepath.Join(s.dir, name)
			raw, err := os.ReadFile(metaPath)
			if err != nil {
				continue
			}
			var staged Staged
			if json.Unmarshal(raw, &staged) != nil || !now.Before(staged.ExpiresAt) {
				_ = os.Remove(metaPath)
				_ = os.Remove(s.Path(id))
			}
			continue
		}
		if strings.HasSuffix(name, dataSuffix) {
			id := strings.TrimSuffix(name, dataSuffix)
			if _, err := os.Stat(filepath.Join(s.dir, id+metadataSuffix)); errors.Is(err, os.ErrNotExist) {
				_ = os.Remove(filepath.Join(s.dir, name))
			}
		}
	}
}

func newID() (string, error) {
	var b [12]byte
	if _, err := rand.Read(b[:]); err != nil {
		return "", err
	}
	return idPrefix + hex.EncodeToString(b[:]), nil
}

func validID(id string) bool {
	if !strings.HasPrefix(id, idPrefix) || len(id) != len(idPrefix)+24 {
		return false
	}
	for _, r := range id[len(idPrefix):] {
		if (r < '0' || r > '9') && (r < 'a' || r > 'f') {
			return false
		}
	}
	return true
}

func writeAtomic(dir, name string, data []byte) error {
	f, err := os.CreateTemp(dir, ".meta-*")
	if err != nil {
		return err
	}
	tmp := f.Name()
	keep := false
	defer func() {
		_ = f.Close()
		if !keep {
			_ = os.Remove(tmp)
		}
	}()
	if _, err := f.Write(data); err != nil {
		return err
	}
	if err := f.Sync(); err != nil {
		return err
	}
	if err := f.Close(); err != nil {
		return err
	}
	if err := os.Chmod(tmp, 0o600); err != nil {
		return err
	}
	if err := os.Rename(tmp, filepath.Join(dir, name)); err != nil {
		return err
	}
	keep = true
	return nil
}
