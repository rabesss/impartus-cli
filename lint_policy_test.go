package main

import (
	"fmt"
	"go/parser"
	"go/token"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"

	"go.yaml.in/yaml/v3"
)

var (
	// The golangci-lint filter strips leading slashes and spaces from line comments.
	nolintCandidatePattern = regexp.MustCompile(`^//[/\s]*nolint(?:\s|:|$)`)
	nolintDirectivePattern = regexp.MustCompile(`^//nolint:([A-Za-z0-9_,\-]+)(?:\s+//\s*(.+))?$`)
	forbiddenProdLinters   = map[string]bool{
		"gocyclo":  true,
		"gocognit": true,
		"funlen":   true,
	}
)

type golangciConfig struct {
	Linters struct {
		Enable []string `yaml:"enable"`
	} `yaml:"linters"`
}

func TestNolintDirectivesTargetEnabledLintersAndAvoidComplexitySuppressions(t *testing.T) {
	rawConfig, err := os.ReadFile(".golangci.yml")
	if err != nil {
		t.Fatalf("read .golangci.yml: %v", err)
	}
	var cfg golangciConfig
	if unmarshalErr := yaml.Unmarshal(rawConfig, &cfg); unmarshalErr != nil {
		t.Fatalf("parse .golangci.yml: %v", unmarshalErr)
	}
	enabled := make(map[string]bool, len(cfg.Linters.Enable))
	for _, name := range cfg.Linters.Enable {
		enabled[strings.TrimSpace(name)] = true
	}
	if len(enabled) == 0 {
		t.Fatal(".golangci.yml defines no enabled linters")
	}

	fset := token.NewFileSet()
	err = walkRepositoryGoFiles(".", func(path string) error {
		file, parseErr := parser.ParseFile(fset, path, nil, parser.ParseComments)
		if parseErr != nil {
			return parseErr
		}
		isTest := strings.HasSuffix(path, "_test.go")
		for _, group := range file.Comments {
			for _, comment := range group.List {
				if violation := nolintViolation(comment.Text, isTest, enabled); violation != "" {
					pos := fset.Position(comment.Pos())
					t.Errorf("%s:%d: %q %s", pos.Filename, pos.Line, comment.Text, violation)
				}
			}
		}
		return nil
	})
	if err != nil {
		t.Fatalf("walk Go files: %v", err)
	}
}

func walkRepositoryGoFiles(root string, visit func(string) error) error {
	root = filepath.Clean(root)
	frontend := filepath.Join(root, "ui")
	return filepath.WalkDir(root, func(path string, entry fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if entry.IsDir() {
			if path == root {
				return nil
			}
			if path == frontend {
				return filepath.SkipDir
			}
			switch entry.Name() {
			case ".factory", ".git", "vendor":
				return filepath.SkipDir
			}
			if strings.HasPrefix(entry.Name(), ".venv") {
				return filepath.SkipDir
			}
			// Nested repositories have a .git directory, or a .git file for worktrees.
			_, err := os.Lstat(filepath.Join(path, ".git"))
			if err == nil {
				return filepath.SkipDir
			}
			if !os.IsNotExist(err) {
				return err
			}
			return nil
		}
		if strings.HasSuffix(path, ".go") {
			return visit(path)
		}
		return nil
	})
}

func nolintViolation(text string, isTest bool, enabled map[string]bool) string {
	if !nolintCandidatePattern.MatchString(text) {
		return ""
	}
	match := nolintDirectivePattern.FindStringSubmatch(text)
	if match == nil {
		return "must name specific enabled linter(s) and explain why (`//nolint:<linter> // reason`)"
	}
	if strings.TrimSpace(match[2]) == "" {
		return "is missing an explanation (`//nolint:<linter> // reason`)"
	}
	for name := range strings.SplitSeq(match[1], ",") {
		if name == "" {
			return "contains an empty linter name"
		}
		if !enabled[name] {
			return fmt.Sprintf("targets linter %q which is not enabled in .golangci.yml", name)
		}
		if !isTest && forbiddenProdLinters[name] {
			return fmt.Sprintf("suppresses %s in production code; refactor into smaller cohesive helpers instead", name)
		}
	}
	return ""
}

func TestNolintDirectiveSyntax(t *testing.T) {
	enabled := map[string]bool{"errcheck": true, "gocyclo": true}
	for _, test := range []struct {
		comment string
		want    string
	}{
		{"///nolint:gocyclo // reason", "must name specific enabled linter(s)"},
		{"//  / nolint:gocyclo // reason", "must name specific enabled linter(s)"},
		{"// nolint:gocyclo // reason", "must name specific enabled linter(s)"},
		{"//nolint:,, // reason", "contains an empty linter name"},
		{"//nolint:errcheck, // reason", "contains an empty linter name"},
		{"//nolint:errcheck,gocyclo // reason", ""},
		{"// nolintlint requires explanations", ""},
		{"/*nolint:gocyclo*/", ""},
	} {
		t.Run(test.comment, func(t *testing.T) {
			got := nolintViolation(test.comment, true, enabled)
			if (test.want == "" && got != "") || !strings.Contains(got, test.want) {
				t.Errorf("violation = %q, want %q", got, test.want)
			}
		})
	}
}

func TestWalkRepositoryGoFilesSkipsLocalToolingAndNestedCheckouts(t *testing.T) {
	root := t.TempDir()
	for _, file := range []string{
		".git",
		".factory/mission.go",
		"internal/.factory/fixture.go",
		"vendor/dependency.go",
		".venv/tool.go",
		".venv-desloppify/tool.go",
		"ui/fixture.go",
		"internal/ui/nested.go",
		"checkout/.git/HEAD",
		"checkout/main.go",
		"nested/worktree/.git",
		"nested/worktree/main.go",
		"internal/tagged_windows.go",
	} {
		path := filepath.Join(root, file)
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte("//go:build windows\n\npackage fixture\n"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	var visited []string
	err := walkRepositoryGoFiles(root, func(path string) error {
		visited = append(visited, path)
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	want := []string{
		filepath.Join(root, "internal", "tagged_windows.go"),
		filepath.Join(root, "internal", "ui", "nested.go"),
	}
	if len(visited) != len(want) || visited[0] != want[0] || visited[1] != want[1] {
		t.Errorf("visited %v, want %v", visited, want)
	}
}
