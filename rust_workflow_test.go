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
			ID         string         `yaml:"id"`
			With       map[string]any `yaml:"with"`
			Uses       string         `yaml:"uses"`
			Run        string         `yaml:"run"`
			If         string         `yaml:"if"`
			WorkingDir string         `yaml:"working-directory"`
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
		"gui/**",
		"rust-toolchain",
		"rust-toolchain.toml",
		"rustfmt.toml",
		".rustfmt.toml",
		"clippy.toml",
		".clippy.toml",
		".cargo/**",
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

	const workspaceGuard = "steps.workspace.outputs.present == 'true'"
	checks := []string{
		"cargo fmt --all --check",
		"cargo clippy --all-targets --workspace --locked -- -D warnings",
		"cargo test --workspace --locked",
	}
	for _, target := range []struct {
		job, manifest, dir string
		required           []string
	}{
		{"check", "Cargo.toml", "", append(slices.Clone(checks),
			"cargo clippy --all-targets --workspace --all-features --locked -- -D warnings",
			"cargo test --workspace --all-features --locked",
		)},
		{"gui", "gui/Cargo.toml", "gui", checks},
	} {
		t.Run(target.job, func(t *testing.T) {
			job, ok := wf.Jobs[target.job]
			if !ok {
				t.Fatalf("missing Rust job %q", target.job)
			}
			detected := false
			ran := map[string]bool{}
			for _, step := range job.Steps {
				if step.ID == "workspace" && step.WorkingDir == "" && step.If == "" &&
					strings.HasPrefix(strings.TrimSpace(step.Run), "if [ -f "+target.manifest+" ]; then") &&
					strings.Contains(step.Run, `echo "present=true" >> "$GITHUB_OUTPUT"`) {
					detected = true
				}
				command := strings.TrimSpace(step.Run)
				if !slices.Contains(target.required, command) {
					continue
				}
				if !detected {
					t.Errorf("%q must follow a workspace detector for %s", command, target.manifest)
				}
				if step.If != workspaceGuard {
					t.Errorf("%q must be guarded by %q, got %q", command, workspaceGuard, step.If)
				}
				if step.WorkingDir != target.dir {
					t.Errorf("%q working-directory = %q, want %q", command, step.WorkingDir, target.dir)
				}
				ran[command] = true
			}
			for _, command := range target.required {
				if !ran[command] {
					t.Errorf("missing %q", command)
				}
			}
		})
	}
}

func TestRustWorkflowCheckoutDropsCredentials(t *testing.T) {
	_, wf := readRustWorkflow(t)

	for name, job := range wf.Jobs {
		for _, step := range job.Steps {
			if !strings.HasPrefix(step.Uses, "actions/checkout@") {
				continue
			}
			if step.With["persist-credentials"] != false {
				t.Errorf("job %s: checkout must set persist-credentials: false so build scripts and tests cannot read the token", name)
			}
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
