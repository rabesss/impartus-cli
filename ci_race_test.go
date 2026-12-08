package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"

	"go.yaml.in/yaml/v3"
)

// TestCIRaceDetectorCoversEveryConcurrentPackage inspects the AST of every Go
// package in the module for concurrency primitives (goroutines, channels, sync,
// sync/atomic) and verifies that the CI `-race` step in .github/workflows/ci.yml
// covers every concurrent package while never excluding a concurrent package.
func TestCIRaceDetectorCoversEveryConcurrentPackage(t *testing.T) {
	modulePath := goModModulePath(t)
	packages := listRepoPackages(t, ".")
	allPackages := make([]string, 0, len(packages))
	for _, pkg := range packages {
		allPackages = append(allPackages, pkg.ImportPath)
	}
	concurrent := concurrentPackages(t, packages)
	if len(concurrent) == 0 {
		t.Fatal("AST scan found no concurrent packages; check scanner logic")
	}

	content := readRepoFile(t, ".github/workflows/ci.yml")
	var workflow workflowFile
	if err := yaml.Unmarshal([]byte(content), &workflow); err != nil {
		t.Fatalf("parse .github/workflows/ci.yml: %v", err)
	}
	testJob, ok := workflow.Jobs["test"]
	if !ok {
		t.Fatal(".github/workflows/ci.yml has no test job")
	}

	covered := make(map[string]bool)
	for _, step := range testJob.Steps {
		if strings.TrimSpace(step.If) != "" || step.ContinueOnError {
			continue
		}
		packages, err := resolveRaceStepPackages(t, step.Run, modulePath, allPackages)
		if err != nil {
			t.Fatalf("resolve CI race coverage in step %q: %v", step.Name, err)
		}
		for _, pkg := range packages {
			covered[pkg] = true
		}
	}
	if len(covered) == 0 {
		t.Fatal(".github/workflows/ci.yml test job has no `go test -race` step covering a module package")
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
	for _, line := range strings.Split(readRepoFile(t, "go.mod"), "\n") {
		if after, ok := strings.CutPrefix(strings.TrimSpace(line), "module "); ok {
			return strings.TrimSpace(after)
		}
	}
	t.Fatal("go.mod has no module directive")
	return ""
}

type racePackage struct {
	ImportPath   string
	Dir          string
	GoFiles      []string
	CgoFiles     []string
	TestGoFiles  []string
	XTestGoFiles []string
}

func listRepoPackages(t *testing.T, dir string) []racePackage {
	t.Helper()
	cmd := exec.CommandContext(t.Context(), "go", "list", "-json", "./...")
	cmd.Dir = dir
	output, err := cmd.Output()
	if err != nil {
		var exitErr *exec.ExitError
		if errors.As(err, &exitErr) {
			t.Fatalf("go list -json ./... in %s: %v\n%s", dir, err, exitErr.Stderr)
		}
		t.Fatalf("go list -json ./... in %s: %v", dir, err)
	}

	var packages []racePackage
	decoder := json.NewDecoder(bytes.NewReader(output))
	for {
		var pkg racePackage
		err := decoder.Decode(&pkg)
		if err == io.EOF {
			return packages
		}
		if err != nil {
			t.Fatalf("decode go list metadata: %v", err)
		}
		packages = append(packages, pkg)
	}
}

func concurrentPackages(t *testing.T, packages []racePackage) []string {
	t.Helper()
	fset := token.NewFileSet()
	var concurrent []string
	for _, pkg := range packages {
		for _, name := range slices.Concat(pkg.GoFiles, pkg.CgoFiles, pkg.TestGoFiles, pkg.XTestGoFiles) {
			file, err := parser.ParseFile(fset, filepath.Join(pkg.Dir, name), nil, 0)
			if err != nil {
				t.Fatal(err)
			}
			if fileUsesConcurrency(file) {
				concurrent = append(concurrent, pkg.ImportPath)
				break
			}
		}
	}
	return concurrent
}

func fileUsesConcurrency(file *ast.File) bool {
	for _, imp := range file.Imports {
		path, err := strconv.Unquote(imp.Path.Value)
		if err == nil && (path == "sync" || path == "sync/atomic") {
			return true
		}
	}
	for node := range ast.Preorder(file) {
		switch node := node.(type) {
		case *ast.GoStmt, *ast.ChanType, *ast.SendStmt:
			return true
		case *ast.UnaryExpr:
			if node.Op == token.ARROW {
				return true
			}
		}
	}
	return false
}

// Keep the supported Bash forms narrow so an unrecognized command cannot
// silently broaden the package set. The workflow itself is never executed.
var (
	raceShellComment = regexp.MustCompile(`'[^']*'|"([^"\\]|\\.)*"|\\.|(^|[ \t]+)#.*`)
	raceTestCommand  = regexp.MustCompile(`^go[ \t]+test([ \t]+|$)`)
	raceFlagMention  = regexp.MustCompile(`[ \t'"]--?race([= \t'"]|$)`)
	raceListCapture  = regexp.MustCompile(`^([A-Za-z_][A-Za-z_0-9]*)=\$\(go list \./\.\.\.\)$`)
	raceArrayCapture = regexp.MustCompile(`^mapfile -t ([A-Za-z_][A-Za-z_0-9]*) < <\((go list \./\.\.\.|printf '%s' "\$([A-Za-z_][A-Za-z_0-9]*)")(?:[ \t]*\|[ \t]*(grep[ \t]+.+))?\)$`)
	raceArrayGuard   = regexp.MustCompile(`^\(\( \$\{#([A-Za-z_][A-Za-z_0-9]*)\[@\]\} > 0 \)\) \|\| \{ echo "::error::[^"$\x60\\]+"; exit 1; \}$`)
	raceArrayArg     = regexp.MustCompile(`^"\$\{([A-Za-z_][A-Za-z_0-9]*)\[@\]\}"$`)
	raceShellWord    = regexp.MustCompile(`^(?:"\$\{[A-Za-z_][A-Za-z_0-9]*\[@\]\}"|(?:--regexp=)?(?:'[^']*'|"[^"\\$\x60]*\$?")|[-a-zA-Z0-9_./:=+,]+\$?)([ \t]+|$)`)
	racePackagePath  = regexp.MustCompile(`^[-a-zA-Z0-9_./]+$`)
)

func resolveRaceStepPackages(t *testing.T, script, modulePath string, allPackages []string) ([]string, error) {
	t.Helper()
	lines := strings.Split(script, "\n")
	hasRaceCommand := false
	for i, line := range lines {
		line = raceShellComment.ReplaceAllStringFunc(line, func(part string) string {
			if strings.HasPrefix(strings.TrimLeft(part, " \t"), "#") {
				return ""
			}
			return part
		})
		lines[i] = strings.TrimSpace(line)
		hasRaceCommand = hasRaceCommand || (raceTestCommand.MatchString(lines[i]) && raceFlagMention.MatchString(lines[i]))
	}
	if !hasRaceCommand {
		return nil, nil
	}

	lists := make(map[string]bool)
	arrays := make(map[string][]string)
	var covered []string
	for _, line := range lines {
		switch {
		case line == "", line == "set -euo pipefail", line == "go list ./...":
		case raceListCapture.MatchString(line):
			lists[raceListCapture.FindStringSubmatch(line)[1]] = true
		case raceArrayCapture.MatchString(line):
			match := raceArrayCapture.FindStringSubmatch(line)
			if match[3] != "" && !lists[match[3]] {
				return nil, fmt.Errorf("package list %q has no supported go list assignment", match[3])
			}
			packages, err := filterRacePackages(t, match[4], allPackages)
			if err != nil {
				return nil, err
			}
			arrays[match[1]] = packages
		case raceArrayGuard.MatchString(line):
			if len(arrays[raceArrayGuard.FindStringSubmatch(line)[1]]) == 0 {
				return nil, fmt.Errorf("race package guard requires a nonempty array: %s", line)
			}
		case raceTestCommand.MatchString(line):
			args, err := raceShellWords(line)
			if err != nil {
				return nil, err
			}
			packages, err := raceTestPackages(args[2:], modulePath, allPackages, arrays)
			if err != nil {
				return nil, err
			}
			covered = append(covered, packages...)
		default:
			return nil, fmt.Errorf("unsupported line in race step: %s", line)
		}
	}
	return covered, nil
}

func raceShellWords(line string) ([]string, error) {
	var words []string
	for line = strings.TrimSpace(line); line != ""; line = strings.TrimLeft(line, " \t") {
		match := raceShellWord.FindStringIndex(line)
		if match == nil {
			return nil, fmt.Errorf("unsupported shell arguments: %s", line)
		}
		words = append(words, strings.TrimRight(line[:match[1]], " \t"))
		line = line[match[1]:]
	}
	return words, nil
}

func raceShellLiteral(word string) string {
	if strings.HasPrefix(word, "'") || strings.HasPrefix(word, `"`) {
		return word[1 : len(word)-1]
	}
	return word
}

func filterRacePackages(t *testing.T, filter string, allPackages []string) ([]string, error) {
	t.Helper()
	if filter == "" {
		return allPackages, nil
	}
	words, err := raceShellWords(filter)
	if err != nil {
		return nil, fmt.Errorf("parse race package filter: %w", err)
	}
	options, err := raceGrepOptions(words[1:])
	if err != nil {
		return nil, err
	}

	grepPath, err := exec.LookPath("grep")
	if err != nil {
		t.Skip("grep is unavailable")
	}

	// Pass only validated options to grep so the guard uses the same BRE and
	// ERE semantics as the workflow. Package names are input, never arguments.
	cmd := exec.CommandContext(t.Context(), grepPath, options...)
	cmd.Stdin = strings.NewReader(strings.Join(allPackages, "\n"))
	output, err := cmd.Output()
	var exitErr *exec.ExitError
	switch {
	case err == nil:
		return strings.Fields(string(output)), nil
	case errors.As(err, &exitErr) && exitErr.ExitCode() == 1:
		return nil, nil // grep found no matching lines
	case exitErr != nil:
		return nil, fmt.Errorf("apply race package filter: %w: %s", err, exitErr.Stderr)
	default:
		return nil, fmt.Errorf("apply race package filter: %w", err)
	}
}

func raceGrepOptions(words []string) ([]string, error) {
	var options []string
	invert, positional := false, false
	for len(words) > 0 {
		raw := words[0]
		word := raceShellLiteral(raw)
		words = words[1:]
		if positional || raceArrayArg.MatchString(raw) {
			return nil, fmt.Errorf("unsupported race grep argument %q", raw)
		}
		switch {
		case word == "-v" || word == "--invert-match":
			invert = true
		case word == "-E" || word == "--extended-regexp":
			options = append(options, "-E")
		case word == "-Ev" || word == "-vE":
			options = append(options, "-E")
			invert = true
		case word == "-e" || word == "--regexp":
			if len(words) == 0 || raceArrayArg.MatchString(words[0]) {
				return nil, fmt.Errorf("race grep option %q requires a literal pattern", word)
			}
			options = append(options, "-e", raceShellLiteral(words[0]))
			words = words[1:]
		case strings.HasPrefix(word, "--regexp="):
			pattern := strings.TrimPrefix(word, "--regexp=")
			if strings.HasPrefix(raw, "--regexp=") {
				pattern = raceShellLiteral(pattern)
			}
			options = append(options, "-e", pattern)
		case strings.HasPrefix(word, "-"):
			return nil, fmt.Errorf("unsupported race grep option %q", word)
		default:
			if slices.Contains(options, "-e") {
				return nil, fmt.Errorf("unsupported race grep input file %q", word)
			}
			options = append(options, "-e", word)
			positional = true
		}
	}
	if !invert || !slices.Contains(options, "-e") {
		return nil, fmt.Errorf("race grep filter requires -v and a pattern")
	}
	return append(options, "-v"), nil
}

func raceTestPackages(words []string, modulePath string, allPackages []string, arrays map[string][]string) ([]string, error) {
	race := false
	var patterns []string
	hasPackageArg := false
	for len(words) > 0 {
		raw := words[0]
		word := raceShellLiteral(raw)
		words = words[1:]
		flag, isFlag := strings.CutPrefix(word, "-")
		if !isFlag {
			hasPackageArg = true
			if match := raceArrayArg.FindStringSubmatch(raw); match != nil {
				packages, ok := arrays[match[1]]
				if !ok {
					return nil, fmt.Errorf("race array %q has no supported mapfile assignment", match[1])
				}
				patterns = append(patterns, packages...)
			} else {
				patterns = append(patterns, word)
			}
			continue
		}
		if hasPackageArg {
			return nil, fmt.Errorf("race step flags must precede package arguments: %q", word)
		}

		name, value, hasValue := strings.Cut(strings.TrimPrefix(flag, "-"), "=")
		switch name {
		case "race":
			race = true
			if hasValue {
				enabled, err := strconv.ParseBool(value)
				if err != nil {
					return nil, fmt.Errorf("invalid -race value %q: %w", value, err)
				}
				race = enabled
			}
		case "count", "timeout":
			if !hasValue {
				if len(words) == 0 {
					return nil, fmt.Errorf("missing value for %s", word)
				}
				value = raceShellLiteral(words[0])
				words = words[1:]
			}
			if name == "count" {
				if count, err := strconv.Atoi(value); err != nil || count < 1 {
					return nil, fmt.Errorf("race step needs a positive test count, got %q", value)
				}
			} else if _, err := time.ParseDuration(value); err != nil {
				return nil, fmt.Errorf("invalid -timeout value %q: %w", value, err)
			}
		default:
			return nil, fmt.Errorf("unsupported go test flag %q in race step", word)
		}
	}
	if !race {
		return nil, nil
	}
	if !hasPackageArg {
		patterns = []string{"."}
	}
	return expandRacePatterns(patterns, modulePath, allPackages)
}

func expandRacePatterns(patterns []string, modulePath string, allPackages []string) ([]string, error) {
	var covered []string
	for _, pattern := range patterns {
		base, recursive := strings.CutSuffix(pattern, "/...")
		switch {
		case base == ".":
			base = modulePath
		case strings.HasPrefix(base, "./"):
			base = modulePath + "/" + strings.TrimPrefix(base, "./")
		}
		if !racePackagePath.MatchString(base) || strings.Contains(base, "...") ||
			(base != modulePath && !strings.HasPrefix(base, modulePath+"/")) {
			return nil, fmt.Errorf("unsupported race package argument %q", pattern)
		}
		for _, pkg := range allPackages {
			if pkg == base || (recursive && strings.HasPrefix(pkg, base+"/")) {
				covered = append(covered, pkg)
			}
		}
	}
	return covered, nil
}

func TestResolveRaceStepPackages(t *testing.T) {
	const module = "example.com/race"
	const client = module + "/internal/client"
	const secrets = module + "/internal/secrets"
	const server = module + "/internal/server"
	allPackages := []string{module, client, secrets, server}

	for _, tc := range []struct {
		name   string
		script string
		want   []string
		err    string
	}{
		{
			name:   "commented out race command",
			script: "  # go test -race ./...\ngo test ./... # -race",
		},
		{
			name:   "disabled race flag",
			script: "go test -race=false ./...",
		},
		{
			name:   "last race value wins",
			script: "go test -race -race=f ./...",
		},
		{
			name:   "numeric false",
			script: "go test -race=0 ./...",
		},
		{
			name:   "unused go list and trailing comment",
			script: "go list ./...\ngo test -race ./internal/client/... # ./...",
			want:   []string{client},
		},
		{
			name: "unused array",
			script: `mapfile -t RACE_PACKAGES < <(go list ./... | grep -v '/internal/secrets$')
go test -race ./internal/client/...`,
			want: []string{client},
		},
		{
			name: "repeated short exclusion patterns",
			script: `mapfile -t RACE_PACKAGES < <(go list ./... | grep -v -e '/internal/secrets$' -e '/internal/server$')
go test -race "${RACE_PACKAGES[@]}"`,
			want: []string{module, client},
		},
		{
			name: "extended and long exclusion options",
			script: `PACKAGE_LIST=$(go list ./...)
mapfile -t RACE_PACKAGES < <(printf '%s' "$PACKAGE_LIST" | grep -vE --regexp='/internal/(secrets|server)$' --regexp=' # literal') # trailing comment
go test -race "${RACE_PACKAGES[@]}"`,
			want: []string{module, client},
		},
		{
			name: "unsupported exclusion option",
			script: `mapfile -t RACE_PACKAGES < <(go list ./... | grep -v -f exclusions)
go test -race "${RACE_PACKAGES[@]}"`,
			err: "unsupported race grep option",
		},
		{
			name:   "package argument passed to the test binary",
			script: "go test -race ./internal/client/... -args ./...",
			err:    "flags must precede package arguments",
		},
		{
			name:   "unsupported conditional race command",
			script: "if false; then\ngo test -race ./...\nfi",
			err:    "unsupported line in race step",
		},
		{
			name:   "explicit packages",
			script: "go test -race=true -count 1 ./internal/client " + server,
			want:   []string{client, server},
		},
		{
			name:   "bare race command covers the root package",
			script: "go test -race",
			want:   []string{module},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := resolveRaceStepPackages(t, tc.script, module, allPackages)
			if tc.err != "" {
				if err == nil || !strings.Contains(err.Error(), tc.err) {
					t.Fatalf("got %v, want error containing %q", err, tc.err)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			if !slices.Equal(got, tc.want) {
				t.Errorf("covered %v, want %v", got, tc.want)
			}
		})
	}
}

func TestFileUsesConcurrencyWithAPIChannels(t *testing.T) {
	for _, expression := range []string{"<-api.Done()", "api.Results() <- 1"} {
		t.Run(expression, func(t *testing.T) {
			file, err := parser.ParseFile(token.NewFileSet(), "api.go", "package api\nfunc work() { "+expression+" }", 0)
			if err != nil {
				t.Fatal(err)
			}
			if !fileUsesConcurrency(file) {
				t.Errorf("did not detect channel operation %q", expression)
			}
		})
	}
}

func TestConcurrentPackagesIgnoreTestdata(t *testing.T) {
	t.Setenv("GOWORK", "off")
	dir := t.TempDir()
	if err := os.MkdirAll(filepath.Join(dir, "testdata", "fixture"), 0o750); err != nil {
		t.Fatal(err)
	}
	for name, content := range map[string]string{
		"go.mod":                      "module example.com/racefixture\n",
		"worker.go":                   "package worker\nfunc work() { go func() {}() }\n",
		"testdata/fixture/fixture.go": "package fixture\nfunc work() { go func() {}() }\n",
	} {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}
	}

	packages := listRepoPackages(t, dir)
	if len(packages) != 1 || packages[0].ImportPath != "example.com/racefixture" {
		t.Fatalf("go list returned unexpected packages: %+v", packages)
	}
	if got := concurrentPackages(t, packages); !slices.Equal(got, []string{"example.com/racefixture"}) {
		t.Errorf("concurrent packages = %v, want only the module package", got)
	}
}
