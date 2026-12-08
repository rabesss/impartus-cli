package main

import (
	"bytes"
	"errors"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

const maxProductionGoFileLines = 1000

// TestProductionGoFilesStayUnderLineCap enforces the production Go file cap
// from docs/review-checklist.md.
func TestProductionGoFilesStayUnderLineCap(t *testing.T) {
	err := checkProductionGoFileSizes(".", func(path string, lines int) {
		t.Errorf("%s has %d lines, exceeding the %d-line production file cap; split it by concern into focused same-package files", path, lines, maxProductionGoFileLines)
	})
	if err != nil {
		t.Fatalf("walk Go files: %v", err)
	}
}

func checkProductionGoFileSizes(root string, reportOversized func(path string, lines int)) error {
	root = filepath.Clean(root)
	frontend := filepath.Join(root, "ui")
	return filepath.WalkDir(root, func(path string, entry fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if entry.IsDir() {
			return skipProductionGoDirectory(path, root, frontend, entry.Name())
		}
		if !strings.HasSuffix(path, ".go") || strings.HasSuffix(path, "_test.go") {
			return nil
		}
		lines, countErr := countFileLines(path)
		if countErr != nil {
			return countErr
		}
		if lines > maxProductionGoFileLines {
			reportOversized(path, lines)
		}
		return nil
	})
}

func skipProductionGoDirectory(path, root, frontend, name string) error {
	if path == root {
		return nil
	}
	if path == frontend || name == ".factory" || name == ".git" || name == "vendor" || strings.HasPrefix(name, ".venv") {
		return filepath.SkipDir
	}
	_, err := os.Lstat(filepath.Join(path, ".git"))
	switch {
	case err == nil:
		return filepath.SkipDir
	case errors.Is(err, fs.ErrNotExist):
		return nil
	default:
		return err
	}
}

func countFileLines(path string) (int, error) {
	file, err := os.Open(path) // #nosec G304 -- repository source walk in test
	if err != nil {
		return 0, err
	}
	defer func() { _ = file.Close() }() //nolint:errcheck // read-only line count close

	var buffer [64 * 1024]byte
	lines := 0
	unterminated := false
	for {
		n, readErr := file.Read(buffer[:])
		if n > 0 {
			lines += bytes.Count(buffer[:n], []byte{'\n'})
			unterminated = buffer[n-1] != '\n'
		}
		if readErr == io.EOF {
			if unterminated {
				lines++
			}
			return lines, nil
		}
		if readErr != nil {
			return 0, readErr
		}
	}
}

func TestProductionGoFileSizeDirectoryExclusions(t *testing.T) {
	root := t.TempDir()
	oversized := strings.Repeat("// line\n", maxProductionGoFileLines+1)
	for _, path := range []string{
		"internal/ui/big.go",
		"ui/big.go",
		".factory/big.go",
		".git/big.go",
		"vendor/big.go",
		".venv-local/big.go",
		"scratch/worktree/big.go",
		"scratch/clone/big.go",
		"scratch/clone/.git/config",
	} {
		writeGoFileSizeFixture(t, root, path, oversized)
	}
	writeGoFileSizeFixture(t, root, "scratch/worktree/.git", "gitdir: /example/.git/worktrees/local\n")

	var reported []string
	err := checkProductionGoFileSizes(root, func(path string, lines int) {
		reported = append(reported, path)
		if lines != maxProductionGoFileLines+1 {
			t.Errorf("%s has %d lines, want %d", path, lines, maxProductionGoFileLines+1)
		}
	})
	if err != nil {
		t.Fatal(err)
	}
	want := []string{filepath.Join(root, "internal", "ui", "big.go")}
	if !slices.Equal(reported, want) {
		t.Errorf("oversized files = %v, want %v", reported, want)
	}
}

func TestProductionGoFileSizeAcceptsLongLine(t *testing.T) {
	root := t.TempDir()
	path := "long.go"
	writeGoFileSizeFixture(t, root, path, "package fixture\n\nconst long = `"+strings.Repeat("a", 1024*1024+1)+"`")

	lines, err := countFileLines(filepath.Join(root, path))
	if err != nil {
		t.Fatal(err)
	}
	if lines != 3 {
		t.Errorf("line count = %d, want 3", lines)
	}
	err = checkProductionGoFileSizes(root, func(path string, lines int) {
		t.Errorf("%s was reported as oversized with %d lines", path, lines)
	})
	if err != nil {
		t.Fatal(err)
	}
}

func writeGoFileSizeFixture(t *testing.T, root, path, content string) {
	t.Helper()
	path = filepath.Join(root, filepath.FromSlash(path))
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
}
