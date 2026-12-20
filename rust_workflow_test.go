package main

import (
	"fmt"
	"regexp"
	"slices"
	"strings"
	"testing"

	"go.yaml.in/yaml/v3"
)

const rustWorkflowPath = ".github/workflows/rust.yml"

type rustTrigger struct {
	Branches       []string `yaml:"branches"`
	BranchesIgnore []string `yaml:"branches-ignore"`
	Paths          []string `yaml:"paths"`
}

type rustStep struct {
	ID   string         `yaml:"id"`
	With map[string]any `yaml:"with"`
	Uses string         `yaml:"uses"`
	Run  string         `yaml:"run"`
	If   string         `yaml:"if"`
	Dir  string         `yaml:"working-directory"`
}

type rustJob struct {
	Uses  string     `yaml:"uses"`
	Steps []rustStep `yaml:"steps"`
}

type rustWorkflow struct {
	Env map[string]string `yaml:"env"`
	On  struct {
		PullRequest rustTrigger `yaml:"pull_request"`
		Push        rustTrigger `yaml:"push"`
	} `yaml:"on"`
	Jobs map[string]rustJob `yaml:"jobs"`
}

func readRustWorkflow(t *testing.T) rustWorkflow {
	t.Helper()

	var wf rustWorkflow
	if err := yaml.Unmarshal([]byte(readRepoFile(t, rustWorkflowPath)), &wf); err != nil {
		t.Fatalf("parse %s: %v", rustWorkflowPath, err)
	}
	return wf
}

func validateRustFilters(wf rustWorkflow) error {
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
	slices.Sort(required)
	for event, trigger := range map[string]rustTrigger{"pull_request": wf.On.PullRequest, "push": wf.On.Push} {
		paths := slices.Clone(trigger.Paths)
		slices.Sort(paths)
		if !slices.Equal(paths, required) {
			return fmt.Errorf("%s paths: got %q, want %q", event, paths, required)
		}
	}
	if pr := wf.On.PullRequest; len(pr.Branches) != 0 || len(pr.BranchesIgnore) != 0 {
		return fmt.Errorf("pull_request must run for every base branch so stacked Rust PRs are checked")
	}
	if push := wf.On.Push; !slices.Equal(push.Branches, []string{"main"}) || len(push.BranchesIgnore) != 0 {
		return fmt.Errorf("push must be restricted to main")
	}
	return nil
}

func TestRustWorkflowPathFilters(t *testing.T) {
	if err := validateRustFilters(readRustWorkflow(t)); err != nil {
		t.Error(err)
	}
}

func TestRustWorkflowFilterDrift(t *testing.T) {
	for _, pattern := range []string{".cargo/**", "**/*"} {
		wf := readRustWorkflow(t)
		for _, trigger := range []*rustTrigger{&wf.On.PullRequest, &wf.On.Push} {
			if pattern == ".cargo/**" {
				trigger.Paths = slices.DeleteFunc(trigger.Paths, func(s string) bool { return s == pattern })
			} else {
				trigger.Paths = append(trigger.Paths, pattern)
			}
		}
		if validateRustFilters(wf) == nil {
			t.Errorf("accepted simultaneous filter drift: %s", pattern)
		}
	}
}

const rustWorkspaceGuard = "steps.workspace.outputs.present == 'true'"

// Inspect the job as an ordered sequence: outputs are not visible across jobs
// and a detector before checkout would simply skip every command.
func validateRustChecks(wf rustWorkflow) error {
	required := []string{
		"cargo fmt --all --check",
		"cargo clippy --all-targets --workspace --locked -- -D warnings",
		"cargo test --workspace --locked",
		"cargo clippy --all-targets --workspace --all-features --locked -- -D warnings",
		"cargo test --workspace --all-features --locked",
	}
	const detector = `if [ -f Cargo.toml ]; then
  echo "present=true" >> "$GITHUB_OUTPUT"
else
  echo "present=false" >> "$GITHUB_OUTPUT"`
	checkedOut, detected := false, false
	for _, step := range wf.Jobs["check"].Steps {
		if strings.HasPrefix(step.Uses, "actions/checkout@") && step.If == "" {
			checkedOut = true
		}
		command := strings.TrimSpace(step.Run)
		if step.ID == "workspace" {
			if !checkedOut || step.If != "" || detected || !strings.HasPrefix(command, detector+"\n") {
				return fmt.Errorf("check needs an unconditional workspace detector after checkout setting present from Cargo.toml")
			}
			detected = true
		}
		if strings.HasPrefix(command, "cargo ") || strings.HasPrefix(command, "rustup ") || strings.HasPrefix(step.Uses, "Swatinem/rust-cache@") {
			if !detected || step.If != rustWorkspaceGuard {
				return fmt.Errorf("check step %q %q must follow workspace detection and be guarded by %q", step.Uses, command, rustWorkspaceGuard)
			}
		}
		if i := slices.Index(required, command); i >= 0 {
			required = slices.Delete(required, i, i+1)
		}
	}
	if len(required) > 0 {
		return fmt.Errorf("check job missing commands: %q", required)
	}
	return nil
}

func TestRustWorkflowRunsLockedChecks(t *testing.T) {
	if err := validateRustChecks(readRustWorkflow(t)); err != nil {
		t.Error(err)
	}
}

func TestRustWorkflowWorkspaceDrift(t *testing.T) {
	for _, change := range []string{"missing checkout", "late checkout", "wrong output", "other job", "early command", "unguarded"} {
		t.Run(change, func(t *testing.T) {
			wf := readRustWorkflow(t)
			job := wf.Jobs["check"]
			steps := job.Steps
			checkout := slices.IndexFunc(steps, func(s rustStep) bool { return strings.HasPrefix(s.Uses, "actions/checkout@") })
			workspace := slices.IndexFunc(steps, func(s rustStep) bool { return s.ID == "workspace" })
			cargo := slices.IndexFunc(steps, func(s rustStep) bool { return strings.HasPrefix(s.Run, "cargo ") })
			if checkout < 0 || workspace < 0 || cargo < 0 {
				t.Fatal("workflow missing checkout, detector or cargo command")
			}
			switch change {
			case "missing checkout":
				job.Steps = slices.Delete(steps, checkout, checkout+1)
			case "late checkout":
				steps[checkout], steps[workspace] = steps[workspace], steps[checkout]
			case "wrong output":
				steps[workspace].Run = strings.ReplaceAll(steps[workspace].Run, "present=true", "presents=true")
			case "other job":
				wf.Jobs["other"] = rustJob{Steps: []rustStep{steps[cargo]}}
				job.Steps = slices.Delete(steps, cargo, cargo+1)
			case "early command":
				steps[workspace], steps[cargo] = steps[cargo], steps[workspace]
			case "unguarded":
				steps[cargo].If = ""
			}
			wf.Jobs["check"] = job
			if validateRustChecks(wf) == nil {
				t.Fatal("accepted broken workspace guard")
			}
		})
	}
}

func validateRustActions(wf rustWorkflow) error {
	pinned := regexp.MustCompile(`^[^\s@]+@[0-9a-f]{40}$`)
	for name, job := range wf.Jobs {
		if job.Uses != "" && !pinned.MatchString(job.Uses) {
			return fmt.Errorf("job %s uses an unpinned workflow %q", name, job.Uses)
		}
		for _, step := range job.Steps {
			if step.Uses != "" && !pinned.MatchString(step.Uses) {
				return fmt.Errorf("job %s uses an unpinned action %q", name, step.Uses)
			}
			if strings.HasPrefix(step.Uses, "actions/checkout@") {
				if value := step.With["persist-credentials"]; value != false && value != "false" {
					return fmt.Errorf("job %s: checkout must explicitly disable persist-credentials", name)
				}
			}
		}
	}
	return nil
}

func TestRustWorkflowActionsUseImmutablePins(t *testing.T) {
	if err := validateRustActions(readRustWorkflow(t)); err != nil {
		t.Error(err)
	}
}

func TestRustWorkflowCheckoutDropsCredentials(t *testing.T) {
	const checkout = `'uses': 'actions/checkout@0123456789012345678901234567890123456789'`
	for _, tc := range []struct {
		step  string
		valid bool
	}{
		{checkout + ", with: {persist-credentials: false}", true},
		{checkout + ", with: {persist-credentials: 'false'}", true},
		{checkout + ", with: {persist-credentials: true}", false},
		{checkout + ", with: {persist-credentials: 'true'}", false},
		{checkout, false},
		{`"uses": "owner/action@main"`, false},
	} {
		var wf rustWorkflow
		if err := yaml.Unmarshal([]byte("jobs: {check: {steps: [{"+tc.step+"}]}}"), &wf); err != nil {
			t.Fatal(err)
		}
		if err := validateRustActions(wf); (err == nil) != tc.valid {
			t.Errorf("step %s: expected valid=%t, got %v", tc.step, tc.valid, err)
		}
	}
}

func validateRustToolchain(wf rustWorkflow) error {
	if !regexp.MustCompile(`^\d+\.\d+\.\d+$`).MatchString(wf.Env["RUST_TOOLCHAIN"]) {
		return fmt.Errorf("Rust toolchain must be pinned to an exact release")
	}
	const install = `rustup toolchain install "$RUST_TOOLCHAIN" --profile minimal --component rustfmt,clippy
echo "RUSTUP_TOOLCHAIN=$RUST_TOOLCHAIN" >> "$GITHUB_ENV"`
	for _, name := range []string{"check", "gui"} {
		exported := false
		for _, step := range wf.Jobs[name].Steps {
			command := strings.TrimSpace(step.Run)
			if strings.HasPrefix(command, "cargo ") || strings.HasPrefix(step.Uses, "Swatinem/rust-cache@") {
				if !exported {
					return fmt.Errorf("%s: install and export RUSTUP_TOOLCHAIN before cache and Cargo steps", name)
				}
			}
			if command == install && step.If == rustWorkspaceGuard {
				exported = true
			}
		}
		if !exported {
			return fmt.Errorf("%s job must install and export its toolchain", name)
		}
	}
	return nil
}

func TestRustWorkflowToolchainOverride(t *testing.T) {
	wf := readRustWorkflow(t)
	if err := validateRustToolchain(wf); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"check", "gui"} {
		wf := readRustWorkflow(t)
		for i, step := range wf.Jobs[name].Steps {
			wf.Jobs[name].Steps[i].Run = strings.ReplaceAll(step.Run,
				`echo "RUSTUP_TOOLCHAIN=$RUST_TOOLCHAIN" >> "$GITHUB_ENV"`, `rustup default "$RUST_TOOLCHAIN"`)
		}
		if validateRustToolchain(wf) == nil {
			t.Errorf("%s: rustup default can be overridden by a checked-in rust-toolchain file", name)
		}
	}
}

func validateRustGUIChecks(wf rustWorkflow) error {
	required := []string{
		"cargo fmt --all --check",
		"cargo clippy --all-targets --workspace --locked -- -D warnings",
		"cargo test --workspace --locked",
	}
	detected := false
	for _, step := range wf.Jobs["gui"].Steps {
		command := strings.TrimSpace(step.Run)
		if step.ID == "workspace" && step.If == "" && strings.HasPrefix(command, "if [ -f gui/Cargo.toml ]; then") {
			detected = true
		}
		i := slices.Index(required, command)
		if i < 0 {
			continue
		}
		if !detected || step.If != rustWorkspaceGuard || step.Dir != "gui" {
			return fmt.Errorf("gui step %q must follow gui/Cargo.toml detection, be guarded and run in gui/", command)
		}
		required = slices.Delete(required, i, i+1)
	}
	if len(required) > 0 {
		return fmt.Errorf("gui job missing commands: %q", required)
	}
	return nil
}

func TestRustWorkflowRunsGUIChecks(t *testing.T) {
	wf := readRustWorkflow(t)
	if err := validateRustGUIChecks(wf); err != nil {
		t.Fatal(err)
	}
	job := wf.Jobs["gui"]
	for i := range job.Steps {
		job.Steps[i].Dir = ""
	}
	if validateRustGUIChecks(wf) == nil {
		t.Error("accepted gui checks that run in the repository root")
	}
}
