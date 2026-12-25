package history

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestDownloadLog(t *testing.T) {
	path := filepath.Join(t.TempDir(), "sub", "downloads.json")
	l, err := LoadDownloadLog(path)
	if err != nil {
		t.Fatal(err)
	}
	if got := l.Recent(10); len(got) != 0 {
		t.Fatalf("a fresh log has %d events", len(got))
	}

	base := time.Date(2026, 10, 11, 0, 0, 0, 0, time.UTC)
	for i, action := range []string{DownloadMoved, DownloadRelabeled, DownloadRemoved} {
		if err := l.Append(DownloadEvent{Action: action, Names: []string{action}, At: base.Add(time.Duration(i) * time.Hour)}); err != nil {
			t.Fatal(err)
		}
	}

	reloaded, err := LoadDownloadLog(path)
	if err != nil {
		t.Fatal(err)
	}
	got := reloaded.Recent(2)
	if len(got) != 2 || got[0].Action != DownloadRemoved || got[1].Action != DownloadRelabeled {
		t.Fatalf("Recent(2) = %+v, want the newest two, newest first", got)
	}
}

func TestDownloadLog_BadFiles(t *testing.T) {
	dir := t.TempDir()
	empty := filepath.Join(dir, "empty.json")
	if err := os.WriteFile(empty, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	if l, err := LoadDownloadLog(empty); err != nil || len(l.Recent(1)) != 0 {
		t.Errorf("an empty file = %v, want an empty log", err)
	}
	bad := filepath.Join(dir, "bad.json")
	if err := os.WriteFile(bad, []byte("{"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := LoadDownloadLog(bad); err == nil || !strings.Contains(err.Error(), "parsing download history") {
		t.Errorf("a corrupt file = %v", err)
	}
	if _, err := LoadDownloadLog(dir); err == nil || !strings.Contains(err.Error(), "reading download history") {
		t.Errorf("a directory = %v", err)
	}

	blocked := filepath.Join(dir, "blocked.json")
	if err := os.Mkdir(blocked+".tmp", 0o750); err != nil {
		t.Fatal(err)
	}
	l, err := LoadDownloadLog(blocked)
	if err != nil {
		t.Fatal(err)
	}
	if err := l.Append(DownloadEvent{Action: DownloadMoved}); err == nil {
		t.Error("a log that can't be written should say so")
	}
}

// TestDownloadLog_ReportsAFailedSave: the log is the only record of what
// was removed from qBittorrent, so every way of failing to write it comes
// back to the caller.
func TestDownloadLog_ReportsAFailedSave(t *testing.T) {
	tests := []struct {
		name string
		// breakSave runs after a successful load, so the failure is the
		// save's own.
		breakSave func(path string) error
		at        time.Time
		wantErr   string
	}{
		{name: "event cannot be encoded", breakSave: func(string) error { return nil }, at: time.Date(10000, 1, 1, 0, 0, 0, 0, time.UTC), wantErr: "encoding download history"},
		{name: "directory cannot be created", breakSave: func(path string) error { return os.WriteFile(filepath.Dir(path), nil, 0o600) }, wantErr: "creating download history directory"},
		{name: "temp file cannot be written", breakSave: func(path string) error { return os.MkdirAll(path+".tmp", 0o750) }, wantErr: "writing download history"},
		{name: "file replaced by a directory", breakSave: func(path string) error { return os.MkdirAll(path, 0o750) }, wantErr: "saving download history"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "state", "downloads.json")
			l, err := LoadDownloadLog(path)
			if err != nil {
				t.Fatalf("LoadDownloadLog: %v", err)
			}
			if err := tt.breakSave(path); err != nil {
				t.Fatalf("breakSave: %v", err)
			}
			if err := l.Append(DownloadEvent{Action: DownloadMoved, At: tt.at}); err == nil || !strings.Contains(err.Error(), tt.wantErr) {
				t.Fatalf("Append error = %v, want one containing %q", err, tt.wantErr)
			}
		})
	}
}
