package config

import (
	"bytes"
	"encoding/json"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"testing"
)

// runtimeOnlyConfigFields lists JSON fields populated only at runtime (not
// operator-supplied configuration) so schema checks exclude them explicitly.
var runtimeOnlyConfigFields = map[string]bool{
	"token": true,
}

func readContractFile(t *testing.T, name string) string {
	t.Helper()
	path := filepath.Join("..", "..", name)
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	return strings.ReplaceAll(string(data), "\r\n", "\n")
}

func structJSONFields(typ reflect.Type, excluded map[string]bool) ([]string, error) {
	var fields, missing []string
	for field := range typ.Fields() {
		tag := field.Tag.Get("json")
		if !field.IsExported() || tag == "-" {
			continue
		}
		name, _, _ := strings.Cut(tag, ",")
		if name == "" {
			missing = append(missing, field.Name)
			continue
		}
		if !excluded[name] {
			fields = append(fields, name)
		}
	}
	if len(missing) > 0 {
		return nil, fmt.Errorf("%s requires explicit JSON tag names for exported fields: %s", typ, strings.Join(missing, ", "))
	}
	slices.Sort(fields)
	return fields, nil
}

func requireStructJSONFields(t *testing.T, typ reflect.Type, excluded map[string]bool) []string {
	t.Helper()
	fields, err := structJSONFields(typ, excluded)
	if err != nil {
		t.Fatal(err)
	}
	return fields
}

func TestStructJSONFieldsRequiresExplicitNames(t *testing.T) {
	type invalid struct {
		Untagged    string
		OptionsOnly string `json:",omitempty"`
	}
	_, err := structJSONFields(reflect.TypeFor[invalid](), nil)
	if err == nil || !strings.Contains(err.Error(), "Untagged, OptionsOnly") {
		t.Fatalf("expected an error naming both fields without explicit JSON names, got %v", err)
	}

	type valid struct {
		Ignored  string `json:"-"`
		Included string `json:"included,omitempty"`
	}
	keys, err := structJSONFields(reflect.TypeFor[valid](), nil)
	if err != nil || !slices.Equal(keys, []string{"included"}) {
		t.Fatalf("expected only the explicitly tagged key included, got %v, %v", keys, err)
	}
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
	raw := []byte(readContractFile(t, "sample.config.json"))

	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	var cfg Config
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
		requireStructJSONFields(t, reflect.TypeFor[Config](), runtimeOnlyConfigFields),
		"keep sample.config.json in sync with internal/config.Config JSON tags",
	)
	assertKeySetEqual(
		t,
		"sample.config.json watch",
		jsonObjectKeys(t, top["watch"]),
		requireStructJSONFields(t, reflect.TypeFor[WatchConfig](), nil),
		"keep sample.config.json watch keys in sync with internal/config.WatchConfig JSON tags",
	)
	assertKeySetEqual(
		t,
		"sample.config.json progressTracking",
		jsonObjectKeys(t, top["progressTracking"]),
		requireStructJSONFields(t, reflect.TypeFor[ProgressConfig](), nil),
		"keep sample.config.json progressTracking keys in sync with internal/config.ProgressConfig JSON tags",
	)
}

var markdownTableDelimiter = regexp.MustCompile(`^:?-+:?(\s*\|\s*:?-+:?)+$`)

func markdownSectionTableKeys(t *testing.T, markdown, heading string) []string {
	t.Helper()
	_, section, found := strings.Cut(markdown, heading+"\n")
	if !found {
		t.Fatalf("README.md is missing section %q", heading)
	}

	var keys []string
	inTable := false
	for line := range strings.SplitSeq(section, "\n") {
		line = strings.TrimSpace(line)
		if strings.HasPrefix(line, "#") {
			break
		}
		row := strings.TrimSpace(strings.Trim(line, "|"))
		if !inTable {
			inTable = markdownTableDelimiter.MatchString(row)
			continue
		}
		firstCell, _, ok := strings.Cut(row, "|")
		if !ok && line == row {
			inTable = false
			continue
		}
		key := strings.TrimSpace(strings.Trim(strings.TrimSpace(firstCell), "`"))
		keys = append(keys, key)
	}
	slices.Sort(keys)
	return keys
}

func TestMarkdownSectionTableKeysIncludesPlainTextRows(t *testing.T) {
	markdown := "#### Environment Variables\n\n" +
		"| Environment variable | Config field | Notes |\n" +
		"| :--- | ---: | :---: |\n" +
		"| IMPARTUS_OLD_SETTING | oldSetting | Removed |\n" +
		"| `IMPARTUS_USERNAME` | username | Required |\n" +
		"IMPARTUS_VIEWS | views | Optional\n\n" +
		"#### Other Options\n" +
		"| Field | Notes |\n" +
		"| --- | --- |\n" +
		"| unrelated | Another section |\n"

	got := markdownSectionTableKeys(t, markdown, "#### Environment Variables")
	want := []string{"IMPARTUS_OLD_SETTING", "IMPARTUS_USERNAME", "IMPARTUS_VIEWS"}
	if !slices.Equal(got, want) {
		t.Fatalf("environment table keys = %q, want %q", got, want)
	}
}

func TestREADMEConfigTablesMatchSchemaAndEnvVars(t *testing.T) {
	readme := readContractFile(t, "README.md")

	assertKeySetEqual(
		t,
		"README.md Configuration Options table",
		markdownSectionTableKeys(t, readme, "#### Configuration Options"),
		requireStructJSONFields(t, reflect.TypeFor[Config](), runtimeOnlyConfigFields),
		"update README.md Configuration Options when adding or removing config.Config fields",
	)
	assertKeySetEqual(
		t,
		"README.md Progress Tracking Options table",
		markdownSectionTableKeys(t, readme, "#### Progress Tracking Options"),
		requireStructJSONFields(t, reflect.TypeFor[ProgressConfig](), nil),
		"update README.md Progress Tracking Options when adding or removing config.ProgressConfig fields",
	)
	assertKeySetEqual(
		t,
		"README.md Watch Options table",
		markdownSectionTableKeys(t, readme, "#### Watch Options"),
		requireStructJSONFields(t, reflect.TypeFor[WatchConfig](), nil),
		"update README.md Watch Options when adding or removing config.WatchConfig fields",
	)
	assertKeySetEqual(
		t,
		"README.md Environment Variables table",
		markdownSectionTableKeys(t, readme, "#### Environment Variables"),
		envVarNames(),
		"update README.md Environment Variables table when adding or removing IMPARTUS_* overrides in internal/config",
	)
}

// envVarNames enumerates the override names used by the configuration tests.
func envVarNames() []string {
	names := make([]string, 0, len(coreEnvBindings)+len(watchEnvBindings))
	for _, binding := range coreEnvBindings {
		names = append(names, binding.name)
	}
	for _, binding := range watchEnvBindings {
		names = append(names, binding.name)
	}
	slices.Sort(names)
	return names
}

func TestConfigEnvVarsComeFromSingleRegistry(t *testing.T) {
	paths, err := filepath.Glob("*.go")
	if err != nil {
		t.Fatalf("glob config source files: %v", err)
	}
	registered := make(map[string]bool)
	for _, name := range envVarNames() {
		if registered[name] {
			t.Errorf("envVarNames() contains duplicate entry %q", name)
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
				t.Errorf("%s:%d references %q outside coreEnvBindings/watchEnvBindings; register it there so envVarNames() and tests stay in sync", pos.Filename, pos.Line, value)
			}
			return true
		})
	}
	if len(found) == 0 {
		t.Fatal("found no IMPARTUS_* literals in internal/config/*.go")
	}
}
