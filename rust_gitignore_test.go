package main

import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
)

func TestRustCrateIgnorePolicy(t *testing.T) {
	policy, err := os.ReadFile(".gitignore")
	if err != nil {
		t.Fatal(err)
	}
	repo := t.TempDir()
	if err := exec.Command("git", "init", "-q", repo).Run(); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, ".gitignore"), policy, 0o600); err != nil {
		t.Fatal(err)
	}
	for name, wantIgnored := range map[string]bool{
		"config.json":                     true,
		".token":                          true,
		"account.token":                   true,
		"data/library.db":                 true,
		"data/library.db-wal":             true,
		"data/library.db-shm":             true,
		"target/debug/build/generated.rs": true,
		"Cargo.toml":                      false,
		"src/lib.rs":                      false,
		"src/migrations/001_initial.sql":  false,
		"tests/example.rs":                false,
	} {
		path := "crates/example/" + name
		cmd := exec.Command("git", "-C", repo, "-c", "core.excludesfile="+os.DevNull, "check-ignore", "--no-index", "-q", "--", path)
		err := cmd.Run()
		var exit *exec.ExitError
		if err != nil && (!errors.As(err, &exit) || exit.ExitCode() != 1) {
			t.Fatal(err)
		}
		if ignored := err == nil; ignored != wantIgnored {
			t.Errorf("ignored(%s) = %t, want %t", path, ignored, wantIgnored)
		}
	}
}
