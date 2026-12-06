package main

import (
	"bytes"
	"encoding/json"
	"go/ast"
	"go/parser"
	"go/token"
	"path/filepath"
	"reflect"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"testing"

	iconfig "github.com/rabesss/impartus-cli/internal/config"
)

// runtimeOnlyConfigFields lists JSON fields populated only at runtime (not
// operator-supplied configuration) so schema checks exclude them explicitly.
var runtimeOnlyConfigFields = map[string]bool{
	"token": true,
}

func structJSONFields(t *testing.T, typ reflect.Type, excluded map[string]bool) []string {
	t.Helper()
	var fields []string
	for field := range typ.Fields() {
		tag := field.Tag.Get("json")
		if tag == "" || tag == "-" {
			continue
		}
		name, _, _ := strings.Cut(tag, ",")
		if name == "" || excluded[name] {
			continue
		}
		fields = append(fields, name)
	}
	slices.Sort(fields)
	return fields
}

func jsonObjectKeys(t *testing.T, raw []byte) []string {
	t.Helper()
	var object map[string]json.RawMessage
	if err := json.Unmarshal(raw, &object); err != nil {
		t.Fatalf("unmarshal JSON object: %v", err)
	}
	keys := make([]string, 0, len(object))
	for key := range object {
		keys = append(keys, key)
	}
	slices.Sort(keys)
	return keys
}

func assertKeySetEqual(t *testing.T, surface string, got, want []string, fixHint string) {
	t.Helper()
	gotSet := make(map[string]bool, len(got))
	for _, key := range got {
		gotSet[key] = true
	}
	wantSet := make(map[string]bool, len(want))
	for _, key := range want {
		wantSet[key] = true
	}
	for _, key := range want {
		if !gotSet[key] {
			t.Errorf("%s is missing %q; %s", surface, key, fixHint)
		}
	}
	for _, key := range got {
		if !wantSet[key] {
			t.Errorf("%s has unexpected %q; %s", surface, key, fixHint)
		}
	}
}

func TestSampleConfigMatchesConfigSchema(t *testing.T) {
	raw := []byte(readRepoFile(t, "sample.config.json"))

	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	var cfg iconfig.Config
	if err := decoder.Decode(&cfg); err != nil {
		t.Fatalf("sample.config.json does not match config.Config schema: %v", err)
	}

	var top map[string]json.RawMessage
	if err := json.Unmarshal(raw, &top); err != nil {
		t.Fatalf("unmarshal sample.config.json: %v", err)
	}

	assertKeySetEqual(
		t,
		"sample.config.json",
		jsonObjectKeys(t, raw),
		structJSONFields(t, reflect.TypeFor[iconfig.Config](), runtimeOnlyConfigFields),
		"keep sample.config.json in sync with internal/config.Config JSON tags",
	)
	assertKeySetEqual(
		t,
		"sample.config.json watch",
		jsonObjectKeys(t, top["watch"]),
		structJSONFields(t, reflect.TypeFor[iconfig.WatchConfig](), nil),
		"keep sample.config.json watch keys in sync with internal/config.WatchConfig JSON tags",
	)
	assertKeySetEqual(
		t,
		"sample.config.json progressTracking",
		jsonObjectKeys(t, top["progressTracking"]),
		structJSONFields(t, reflect.TypeFor[iconfig.ProgressConfig](), nil),
		"keep sample.config.json progressTracking keys in sync with internal/config.ProgressConfig JSON tags",
	)
}

var markdownTableFirstColPattern = regexp.MustCompile("^\\|\\s*`([^`]+)`\\s*\\|")

func markdownSectionTableKeys(t *testing.T, markdown, heading string) []string {
	t.Helper()
	_, after, found := strings.Cut(markdown, heading+"\n")
	if !found {
		t.Fatalf("README.md is missing section %q", heading)
	}
	var keys []string
	for _, line := range strings.Split(after, "\n") {
		if strings.HasPrefix(line, "#") {
			break
		}
		if match := markdownTableFirstColPattern.FindStringSubmatch(line); match != nil {
			keys = append(keys, match[1])
		}
	}
	slices.Sort(keys)
	return keys
}

func TestREADMEConfigTablesMatchSchemaAndEnvVars(t *testing.T) {
	readme := readRepoFile(t, "README.md")

	assertKeySetEqual(
		t,
		"README.md Configuration Options table",
		markdownSectionTableKeys(t, readme, "#### Configuration Options"),
		structJSONFields(t, reflect.TypeFor[iconfig.Config](), runtimeOnlyConfigFields),
		"update README.md Configuration Options when adding or removing config.Config fields",
	)
	assertKeySetEqual(
		t,
		"README.md Progress Tracking Options table",
		markdownSectionTableKeys(t, readme, "#### Progress Tracking Options"),
		structJSONFields(t, reflect.TypeFor[iconfig.ProgressConfig](), nil),
		"update README.md Progress Tracking Options when adding or removing config.ProgressConfig fields",
	)
	assertKeySetEqual(
		t,
		"README.md Watch Options table",
		markdownSectionTableKeys(t, readme, "#### Watch Options"),
		structJSONFields(t, reflect.TypeFor[iconfig.WatchConfig](), nil),
		"update README.md Watch Options when adding or removing config.WatchConfig fields",
	)
	assertKeySetEqual(
		t,
		"README.md Environment Variables table",
		markdownSectionTableKeys(t, readme, "#### Environment Variables"),
		iconfig.EnvVarNames(),
		"update README.md Environment Variables table when adding or removing IMPARTUS_* overrides in internal/config",
	)
}

func TestConfigEnvVarsComeFromSingleRegistry(t *testing.T) {
	paths, err := filepath.Glob("internal/config/*.go")
	if err != nil {
		t.Fatalf("glob internal/config/*.go: %v", err)
	}
	registered := make(map[string]bool)
	for _, name := range iconfig.EnvVarNames() {
		if registered[name] {
			t.Errorf("config.EnvVarNames() contains duplicate entry %q", name)
		}
		registered[name] = true
	}

	fileSet := token.NewFileSet()
	found := make(map[string]bool)
	for _, path := range paths {
		if strings.HasSuffix(path, "_test.go") {
			continue
		}
		file, parseErr := parser.ParseFile(fileSet, path, nil, 0)
		if parseErr != nil {
			t.Fatalf("parse %s: %v", path, parseErr)
		}
		ast.Inspect(file, func(node ast.Node) bool {
			literal, ok := node.(*ast.BasicLit)
			if !ok || literal.Kind != token.STRING {
				return true
			}
			value, unquoteErr := strconv.Unquote(literal.Value)
			if unquoteErr != nil || !strings.HasPrefix(value, "IMPARTUS_") {
				return true
			}
			found[value] = true
			if !registered[value] {
				pos := fileSet.Position(literal.Pos())
				t.Errorf("%s:%d references %q outside coreEnvBindings/watchEnvBindings; register it there so config.EnvVarNames() and tests stay in sync", pos.Filename, pos.Line, value)
			}
			return true
		})
	}
	if len(found) == 0 {
		t.Fatal("found no IMPARTUS_* literals in internal/config/*.go")
	}
}
