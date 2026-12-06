package main

import (
	"go/ast"
	"go/parser"
	"go/token"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"testing"

	"go.yaml.in/yaml/v3"
)

type ciWorkflowFile struct {
	Jobs map[string]struct {
		Steps []struct {
			Run string `yaml:"run"`
		} `yaml:"steps"`
	} `yaml:"jobs"`
}

var (
	raceStepPattern   = regexp.MustCompile(`go\s+test\s+[^\n]*-race\b`)
	grepVExcludeRegex = regexp.MustCompile(`grep\s+-v\s+['"]?([^\s'"|;)]+)['"]?`)
)

// TestCIRaceDetectorCoversEveryConcurrentPackage inspects the AST of every Go
// package in the module for concurrency primitives (goroutines, channels, sync,
// sync/atomic) and verifies that the CI `-race` step in .github/workflows/ci.yml
// covers every concurrent package while never excluding a concurrent package.
func TestCIRaceDetectorCoversEveryConcurrentPackage(t *testing.T) {
	modulePath := goModModulePath(t)
	allPackages := listRepoPackages(t)
	concurrent := concurrentPackages(t, modulePath)
	if len(concurrent) == 0 {
		t.Fatal("AST scan found no concurrent packages; check scanner logic")
	}

	content, err := os.ReadFile(".github/workflows/ci.yml")
	if err != nil {
		t.Fatalf("read .github/workflows/ci.yml: %v", err)
	}
	var workflow ciWorkflowFile
	if err := yaml.Unmarshal(content, &workflow); err != nil {
		t.Fatalf("parse .github/workflows/ci.yml: %v", err)
	}
	testJob, ok := workflow.Jobs["test"]
	if !ok {
		t.Fatal(".github/workflows/ci.yml has no test job")
	}

	covered := make(map[string]bool)
	foundRaceStep := false
	for _, step := range testJob.Steps {
		if !raceStepPattern.MatchString(step.Run) {
			continue
		}
		foundRaceStep = true
		for _, pkg := range resolveRaceStepPackages(t, step.Run, modulePath, allPackages) {
			covered[pkg] = true
		}
	}
	if !foundRaceStep {
		t.Fatal(".github/workflows/ci.yml test job has no `go test -race` step")
	}

	var missing []string
	for _, pkg := range concurrent {
		if !covered[pkg] {
			missing = append(missing, pkg)
		}
	}
	if len(missing) > 0 {
		t.Errorf("CI `-race` step does not cover concurrent package(s): %v; include them in .github/workflows/ci.yml `go test -race`", missing)
	}
}

func goModModulePath(t *testing.T) string {
	t.Helper()
	raw, err := os.ReadFile("go.mod")
	if err != nil {
		t.Fatalf("read go.mod: %v", err)
	}
	for _, line := range strings.Split(string(raw), "\n") {
		if after, ok := strings.CutPrefix(strings.TrimSpace(line), "module "); ok {
			return strings.TrimSpace(after)
		}
	}
	t.Fatal("go.mod has no module directive")
	return ""
}

func listRepoPackages(t *testing.T) []string {
	t.Helper()
	output, err := exec.CommandContext(t.Context(), "go", "list", "./...").Output()
	if err != nil {
		t.Fatalf("go list ./...: %v", err)
	}
	var pkgs []string
	for _, line := range strings.Split(strings.TrimSpace(string(output)), "\n") {
		if line = strings.TrimSpace(line); line != "" {
			pkgs = append(pkgs, line)
		}
	}
	return pkgs
}

func concurrentPackages(t *testing.T, modulePath string) []string {
	t.Helper()
	fset := token.NewFileSet()
	found := make(map[string]bool)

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
		if !strings.HasSuffix(path, ".go") {
			return nil
		}
		file, parseErr := parser.ParseFile(fset, path, nil, 0)
		if parseErr != nil {
			return parseErr
		}
		if !fileUsesConcurrency(file) {
			return nil
		}
		dir := filepath.ToSlash(filepath.Dir(path))
		pkg := modulePath
		if dir != "." {
			pkg = modulePath + "/" + dir
		}
		found[pkg] = true
		return nil
	})
	if err != nil {
		t.Fatalf("walk Go packages: %v", err)
	}

	result := make([]string, 0, len(found))
	for pkg := range found {
		result = append(result, pkg)
	}
	slices.Sort(result)
	return result
}

func fileUsesConcurrency(file *ast.File) bool {
	for _, imp := range file.Imports {
		path := strings.Trim(imp.Path.Value, `"`)
		if path == "sync" || path == "sync/atomic" {
			return true
		}
	}
	uses := false
	ast.Inspect(file, func(node ast.Node) bool {
		if uses {
			return false
		}
		switch node.(type) {
		case *ast.GoStmt, *ast.ChanType:
			uses = true
			return false
		}
		return true
	})
	return uses
}

func resolveRaceStepPackages(t *testing.T, script, modulePath string, allPackages []string) []string {
	t.Helper()
	matches := grepVExcludeRegex.FindAllStringSubmatch(script, -1)
	excludes := make([]*regexp.Regexp, 0, len(matches))
	for _, match := range matches {
		re, err := regexp.Compile(match[1])
		if err != nil {
			t.Fatalf("compile race exclusion regex %q: %v", match[1], err)
		}
		excludes = append(excludes, re)
	}

	isExcluded := func(pkg string) bool {
		for _, re := range excludes {
			if re.MatchString(pkg) {
				return true
			}
		}
		return false
	}

	if strings.Contains(script, "go list ./...") || strings.Contains(script, " ./...") {
		var pkgs []string
		for _, pkg := range allPackages {
			if !isExcluded(pkg) {
				pkgs = append(pkgs, pkg)
			}
		}
		return pkgs
	}

	var matched []string
	for _, token := range strings.Fields(script) {
		if !strings.HasPrefix(token, "./") {
			continue
		}
		if prefix, ok := strings.CutSuffix(token, "/..."); ok {
			base := modulePath + "/" + strings.TrimPrefix(prefix, "./")
			for _, pkg := range allPackages {
				if (pkg == base || strings.HasPrefix(pkg, base+"/")) && !isExcluded(pkg) {
					matched = append(matched, pkg)
				}
			}
			continue
		}
		target := modulePath + "/" + strings.TrimPrefix(token, "./")
		if slices.Contains(allPackages, target) && !isExcluded(target) {
			matched = append(matched, target)
		}
	}
	return matched
}
