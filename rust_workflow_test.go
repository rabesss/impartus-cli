package main

import (
	"regexp"
	"slices"
	"strings"
	"testing"

	"go.yaml.in/yaml/v3"
)

const rustWorkflowPath = ".github/workflows/rust.yml"

type rustWorkflow struct {
	On struct {
		PullRequest struct {
			Branches []string `yaml:"branches"`
			Paths    []string `yaml:"paths"`
		} `yaml:"pull_request"`
		Push struct {
			Branches []string `yaml:"branches"`
			Paths    []string `yaml:"paths"`
		} `yaml:"push"`
	} `yaml:"on"`
	Jobs map[string]struct {
		Steps []struct {
			Uses string `yaml:"uses"`
			Run  string `yaml:"run"`
			If   string `yaml:"if"`
		} `yaml:"steps"`
	} `yaml:"jobs"`
}

func readRustWorkflow(t *testing.T) (string, rustWorkflow) {
	t.Helper()

	raw := readRepoFile(t, rustWorkflowPath)
	var wf rustWorkflow
	if err := yaml.Unmarshal([]byte(raw), &wf); err != nil {
		t.Fatalf("parse %s: %v", rustWorkflowPath, err)
	}
	return raw, wf
}

func TestRustWorkflowPathFilters(t *testing.T) {
	_, wf := readRustWorkflow(t)

	required := []string{
		rustWorkflowPath,
		"**/*.rs",
		"**/Cargo.toml",
		"**/Cargo.lock",
		"crates/**",
	}
	for _, path := range required {
		if !slices.Contains(wf.On.PullRequest.Paths, path) {
			t.Errorf("pull_request paths missing %q", path)
		}
		if !slices.Contains(wf.On.Push.Paths, path) {
			t.Errorf("push paths missing %q", path)
		}
	}
	if !slices.Equal(wf.On.PullRequest.Paths, wf.On.Push.Paths) {
		t.Errorf("pull_request and push path filters differ:\n%v\n%v", wf.On.PullRequest.Paths, wf.On.Push.Paths)
	}
	for _, path := range wf.On.PullRequest.Paths {
		if strings.HasSuffix(path, ".go") || path == "go.mod" || path == "go.sum" || path == "**" {
			t.Errorf("Rust workflow must not trigger on Go-only changes, found path %q", path)
		}
	}
	if len(wf.On.PullRequest.Branches) != 0 {
		t.Errorf("pull_request must run for every base branch so stacked Rust PRs are checked, got branches %v", wf.On.PullRequest.Branches)
	}
}

func TestRustWorkflowRunsLockedChecks(t *testing.T) {
	_, wf := readRustWorkflow(t)

	var runs []string
	for _, job := range wf.Jobs {
		for _, step := range job.Steps {
			if step.Run != "" {
				runs = append(runs, strings.TrimSpace(step.Run))
			}
		}
	}
	required := []string{
		"cargo fmt --all --check",
		"cargo clippy --all-targets --workspace --locked -- -D warnings",
		"cargo test --workspace --locked",
	}
	for _, command := range required {
		if !slices.Contains(runs, command) {
			t.Errorf("Rust workflow does not run %q", command)
		}
	}
}

func TestRustWorkflowActionsUseImmutablePins(t *testing.T) {
	raw, _ := readRustWorkflow(t)
	pinnedUse := regexp.MustCompile(`^\s*(?:- )?uses: [^\s@]+@[0-9a-f]{40}(?:\s+#.*)?$`)

	for _, line := range strings.Split(raw, "\n") {
		if !strings.Contains(line, "uses:") {
			continue
		}
		if !pinnedUse.MatchString(line) {
			t.Errorf("action is not pinned to an immutable commit: %q", strings.TrimSpace(line))
		}
	}
}
