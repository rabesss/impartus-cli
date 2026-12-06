package main

import (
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
	nolintDirectivePattern = regexp.MustCompile(`^//\s*nolint(?::([A-Za-z0-9_,\-]+))?(?:\s+//\s*(.+))?$`)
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
	err = filepath.WalkDir(".", func(path string, entry fs.DirEntry, walkErr error) error {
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
		if !strings.HasSuffix(path, ".go") {
			return nil
		}
		file, parseErr := parser.ParseFile(fset, path, nil, parser.ParseComments)
		if parseErr != nil {
			return parseErr
		}
		isTest := strings.HasSuffix(path, "_test.go")
		for _, group := range file.Comments {
			for _, comment := range group.List {
				text := strings.TrimSpace(comment.Text)
				if !strings.HasPrefix(text, "//nolint") && !strings.HasPrefix(text, "// nolint") {
					continue
				}
				pos := fset.Position(comment.Pos())
				checkNolintComment(t, pos.Filename, pos.Line, text, isTest, enabled)
			}
		}
		return nil
	})
	if err != nil {
		t.Fatalf("walk Go files: %v", err)
	}
}

func checkNolintComment(t *testing.T, path string, line int, text string, isTest bool, enabled map[string]bool) {
	t.Helper()

	match := nolintDirectivePattern.FindStringSubmatch(text)
	if match == nil || strings.TrimSpace(match[1]) == "" {
		t.Errorf("%s:%d: %q must name specific enabled linter(s) and explain why (`//nolint:<linter> // reason`)", path, line, text)
		return
	}
	if strings.TrimSpace(match[2]) == "" {
		t.Errorf("%s:%d: %q is missing an explanation (`//nolint:<linter> // reason`)", path, line, text)
	}
	for _, rawName := range strings.Split(match[1], ",") {
		name := strings.TrimSpace(rawName)
		if name == "" {
			continue
		}
		if !enabled[name] {
			t.Errorf("%s:%d: //nolint:%s targets a linter not enabled in .golangci.yml; remove the dead directive", path, line, name)
		}
		if !isTest && forbiddenProdLinters[name] {
			t.Errorf("%s:%d: //nolint:%s suppresses complexity in production code; refactor into smaller cohesive helpers instead", path, line, name)
		}
	}
}
