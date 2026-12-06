package main

import (
	"bufio"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

const maxProductionGoFileLines = 1000

// TestProductionGoFilesStayUnderLineCap enforces the 1000-line production file
// hard cap from docs/review-checklist.md so god files cannot grow back.
func TestProductionGoFilesStayUnderLineCap(t *testing.T) {
	err := filepath.WalkDir(".", func(path string, entry fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if entry.IsDir() {
			name := entry.Name()
			if name == ".git" || name == "ui" || name == "vendor" || strings.HasPrefix(name, ".venv") {
				return filepath.SkipDir
			}
			return nil
		}
		if !strings.HasSuffix(path, ".go") || strings.HasSuffix(path, "_test.go") {
			return nil
		}
		lines, countErr := countFileLines(path)
		if countErr != nil {
			return countErr
		}
		if lines > maxProductionGoFileLines {
			t.Errorf("%s has %d lines, exceeding the %d-line production file cap; split it by concern into focused same-package files", path, lines, maxProductionGoFileLines)
		}
		return nil
	})
	if err != nil {
		t.Fatalf("walk Go files: %v", err)
	}
}

func countFileLines(path string) (int, error) {
	file, err := os.Open(path) // #nosec G304 -- repository source walk in test
	if err != nil {
		return 0, err
	}
	defer func() { _ = file.Close() }() //nolint:errcheck // read-only line count close

	scanner := bufio.NewScanner(file)
	scanner.Buffer(make([]byte, 64*1024), 1024*1024)
	lines := 0
	for scanner.Scan() {
		lines++
	}
	return lines, scanner.Err()
}
