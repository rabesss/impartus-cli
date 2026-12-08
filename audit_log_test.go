package main

import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"slices"
	"strings"
	"testing"

	"go.yaml.in/yaml/v3"
)

const runLoggedScript = "scripts/run-logged.sh"

type runLoggedResult struct {
	status int
	stdout string
	stderr string
}

// runLogged runs the helper from a `bash -e` parent, the shell GitHub uses
// for a run step without an explicit shell, so the status the test sees is the
// status the step would see.
func runLogged(t *testing.T, logPath string, arguments ...string) runLoggedResult {
	t.Helper()
	command := runLoggedCommand(t, logPath, arguments...)
	var stdout, stderr strings.Builder
	command.Stdout = &stdout
	command.Stderr = &stderr
	return runLoggedResult{status: exitStatus(t, command.Run()), stdout: stdout.String(), stderr: stderr.String()}
}

func runLoggedCommand(t *testing.T, logPath string, arguments ...string) *exec.Cmd {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("the audit log helper runs in the Linux Security workflow")
	}
	bash, err := exec.LookPath("bash")
	if err != nil {
		t.Skip("bash is unavailable")
	}
	script, err := filepath.Abs(runLoggedScript)
	if err != nil {
		t.Fatalf("resolve helper path: %v", err)
	}
	parentArguments := append([]string{"-e", "-c", `"$@"`, "bash", script, logPath}, arguments...)
	command := exec.CommandContext(t.Context(), bash, parentArguments...) // #nosec G204 -- test runs the repository helper with fixed arguments
	command.Dir = t.TempDir()
	return command
}

func exitStatus(t *testing.T, err error) int {
	t.Helper()
	if err == nil {
		return 0
	}
	var exitErr *exec.ExitError
	if !errors.As(err, &exitErr) {
		t.Fatalf("run helper: %v", err)
	}
	return exitErr.ExitCode()
}

func readLog(t *testing.T, path string) string {
	t.Helper()
	content, err := os.ReadFile(path) // #nosec G304 -- test-owned log under t.TempDir
	if err != nil {
		t.Fatalf("read log %s: %v", path, err)
	}
	return string(content)
}

func TestRunLoggedHelperIsExecutable(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("executable bits are not tracked on Windows checkouts")
	}
	info, err := os.Stat(runLoggedScript)
	if err != nil {
		t.Fatalf("stat audit log helper: %v", err)
	}
	if info.Mode()&0o111 == 0 {
		t.Error("audit log helper is not executable")
	}
}

func TestRunLoggedPreservesNonzeroProducerStatus(t *testing.T) {
	logPath := filepath.Join(t.TempDir(), "audit.txt")
	result := runLogged(t, logPath, "bash", "-c", "echo to-stdout; echo to-stderr >&2; exit 3")
	if result.status != 3 {
		t.Fatalf("status = %d, want the producer's 3\nstderr:\n%s", result.status, result.stderr)
	}
	log := readLog(t, logPath)
	for _, want := range []string{"to-stdout", "to-stderr"} {
		if !strings.Contains(log, want) {
			t.Errorf("log = %q, want it to hold %q", log, want)
		}
		if !strings.Contains(result.stdout, want) {
			t.Errorf("streamed output = %q, want it to hold %q", result.stdout, want)
		}
	}
	if !strings.Contains(result.stderr, "::error::bash exited with status 3") {
		t.Errorf("stderr = %q, want an error annotation naming the status", result.stderr)
	}
	if strings.Contains(result.stderr, "succeeded") {
		t.Errorf("failed run printed the success line: %q", result.stderr)
	}
}

// TestRunLoggedSucceedsWithClosedStderr checks that the success line on
// stderr cannot turn a successful run into a failure.
func TestRunLoggedSucceedsWithClosedStderr(t *testing.T) {
	logPath := filepath.Join(t.TempDir(), "audit.txt")
	command := runLoggedCommand(t, logPath, "bash", "-c", "echo No vulnerabilities found.")
	if command.Args[3] != `"$@"` {
		t.Fatalf("runLoggedCommand arguments changed: %q", command.Args)
	}
	command.Args[3] = `"$@" 2>&-`
	var stdout strings.Builder
	command.Stdout = &stdout
	if status := exitStatus(t, command.Run()); status != 0 {
		t.Fatalf("status = %d, want 0 with stderr closed", status)
	}
	if log := readLog(t, logPath); log != "No vulnerabilities found.\n" {
		t.Fatalf("log = %q", log)
	}
}

func TestRunLoggedPassesSuccessfulProducer(t *testing.T) {
	logPath := filepath.Join(t.TempDir(), "audit.txt")
	result := runLogged(t, logPath, "bash", "-c", "echo No vulnerabilities found.")
	if result.status != 0 {
		t.Fatalf("status = %d, want 0\nstderr:\n%s", result.status, result.stderr)
	}
	if log := readLog(t, logPath); log != "No vulnerabilities found.\n" {
		t.Fatalf("log = %q", log)
	}
	if strings.Contains(result.stderr, "::error::") {
		t.Fatalf("successful run emitted an error annotation: %q", result.stderr)
	}
	if want := "run-logged: bash succeeded; log saved to " + logPath; !strings.Contains(result.stderr, want) {
		t.Fatalf("stderr = %q, want the success line %q", result.stderr, want)
	}
	if strings.Contains(result.stdout, "run-logged:") {
		t.Fatalf("success line leaked into the streamed output: %q", result.stdout)
	}
}

func TestRunLoggedFailsWhenTheLogCannotBeWritten(t *testing.T) {
	for _, test := range []struct {
		name     string
		producer string
		want     int
	}{
		{name: "successful producer", producer: "echo audit-output", want: 1},
		{name: "failing producer keeps its status", producer: "echo audit-output; exit 5", want: 5},
	} {
		t.Run(test.name, func(t *testing.T) {
			logPath := filepath.Join(t.TempDir(), "missing-directory", "audit.txt")
			result := runLogged(t, logPath, "bash", "-c", test.producer)
			if result.status != test.want {
				t.Fatalf("status = %d, want %d\nstderr:\n%s", result.status, test.want, result.stderr)
			}
			if !strings.Contains(result.stderr, "::error::tee failed writing the log") {
				t.Fatalf("stderr = %q, want an explicit log-write error", result.stderr)
			}
			if strings.Contains(result.stderr, "succeeded") {
				t.Fatalf("run with an unwritable log printed the success line: %q", result.stderr)
			}
			if !strings.Contains(result.stdout, "audit-output") {
				t.Fatalf("streamed output = %q, want the producer output despite the log failure", result.stdout)
			}
		})
	}
}

func TestRunLoggedKeepsProducerAndLogWhenStdoutCloses(t *testing.T) {
	logPath := filepath.Join(t.TempDir(), "audit.txt")
	// The read end is closed, so tee's first write to stdout fails with EPIPE;
	// 4096 lines of 64 bytes (more than a pipe buffer) make sure the producer
	// keeps writing well after that.
	command := runLoggedCommand(t, logPath, "bash", "-c",
		`for i in $(seq 1 4096); do printf '%063d\n' "$i"; done; echo producer-finished; exit 4`)
	reader, writer, err := os.Pipe()
	if err != nil {
		t.Fatalf("create stdout pipe: %v", err)
	}
	if closeErr := reader.Close(); closeErr != nil {
		t.Fatalf("close stdout reader: %v", closeErr)
	}
	command.Stdout = writer
	var stderr strings.Builder
	command.Stderr = &stderr
	runErr := command.Run()
	if closeErr := writer.Close(); closeErr != nil {
		t.Fatalf("close stdout writer: %v", closeErr)
	}
	if status := exitStatus(t, runErr); status != 4 {
		t.Fatalf("status = %d, want the producer's 4\nstderr:\n%s", status, stderr.String())
	}
	log := readLog(t, logPath)
	if !strings.HasSuffix(log, "producer-finished\n") || strings.Count(log, "\n") != 4097 {
		t.Fatalf("log has %d lines, want all 4097 lines through producer-finished", strings.Count(log, "\n"))
	}
}

func TestRunLoggedKeepsProducerSIGPIPEBehaviour(t *testing.T) {
	// Only tee ignores SIGPIPE; a producer killed by it must still fail with
	// its own signal status rather than survive and report success.
	logPath := filepath.Join(t.TempDir(), "audit.txt")
	result := runLogged(t, logPath, "bash", "-c", "kill -PIPE $$; exit 0")
	if result.status != 128+13 {
		t.Fatalf("status = %d, want 141 from the producer's SIGPIPE\nstderr:\n%s", result.status, result.stderr)
	}
}

func TestRunLoggedPassesArgumentsVerbatim(t *testing.T) {
	directory := t.TempDir()
	logPath := filepath.Join(directory, "-audit.txt")
	command := runLoggedCommand(t, "-audit.txt", "printf", "[%s]", "two words", "", "--flag")
	command.Dir = directory
	var stderr strings.Builder
	command.Stderr = &stderr
	if status := exitStatus(t, command.Run()); status != 0 {
		t.Fatalf("status = %d, want 0\nstderr:\n%s", status, stderr.String())
	}
	if log := readLog(t, logPath); log != "[two words][][--flag]" {
		t.Fatalf("log = %q, want each argument passed through unchanged", log)
	}
}

func TestRunLoggedRejectsMissingCommand(t *testing.T) {
	result := runLogged(t, filepath.Join(t.TempDir(), "audit.txt"))
	if result.status != 2 {
		t.Fatalf("status = %d, want usage error 2", result.status)
	}
	if !strings.Contains(result.stderr, "usage:") {
		t.Fatalf("stderr = %q, want usage text", result.stderr)
	}
}

type workflowFile struct {
	Jobs map[string]workflowJob `yaml:"jobs"`
}

type workflowJob struct {
	Permissions map[string]string `yaml:"permissions"`
	Needs       []string          `yaml:"needs"`
	If          string            `yaml:"if"`
	Steps       []workflowStep    `yaml:"steps"`
}

type workflowStep struct {
	ID              string            `yaml:"id"`
	ContinueOnError bool              `yaml:"continue-on-error"`
	Name            string            `yaml:"name"`
	If              string            `yaml:"if"`
	Run             string            `yaml:"run"`
	Uses            string            `yaml:"uses"`
	With            map[string]string `yaml:"with"`
	Env             map[string]string `yaml:"env"`
}

func readSecurityWorkflow(t *testing.T) workflowFile {
	t.Helper()
	content := readRepoFile(t, ".github/workflows/security.yml")
	var workflow workflowFile
	if err := yaml.Unmarshal([]byte(content), &workflow); err != nil {
		t.Fatalf("parse security workflow: %v", err)
	}
	return workflow
}

func TestDependencyAuditKeepsGovulncheckStatusAndLog(t *testing.T) {
	workflow := readSecurityWorkflow(t)
	job, ok := workflow.Jobs["dependency-audit"]
	if !ok {
		t.Fatal("security workflow has no dependency-audit job")
	}
	var audit, upload *workflowStep
	for index := range job.Steps {
		step := &job.Steps[index]
		switch {
		case step.ID == "govulncheck":
			audit = step
		case strings.HasPrefix(step.Uses, "actions/upload-artifact@") && step.With["name"] == "govulncheck-results":
			upload = step
		}
	}
	if audit == nil {
		t.Fatal("dependency-audit job has no govulncheck step")
	}
	if !strings.Contains(audit.Run, "bash scripts/run-logged.sh govulncheck-results.txt govulncheck ./...") {
		t.Errorf("govulncheck step does not run through the status-preserving helper:\n%s", audit.Run)
	}
	if strings.Contains(audit.Run, "| tee") || strings.Contains(audit.Run, "$?") {
		t.Errorf("govulncheck step still captures a pipeline status by hand:\n%s", audit.Run)
	}
	if upload == nil {
		t.Fatal("dependency-audit job no longer uploads govulncheck results")
	}
	if upload.If != "always()" || upload.With["path"] != "govulncheck-results.txt" {
		t.Errorf("upload step if=%q path=%q, want always() and govulncheck-results.txt", upload.If, upload.With["path"])
	}
}

// The summary job runs on a fresh runner with no checkout, so the govulncheck
// log only exists there if it downloads the dependency-audit artifact first.
func TestSecurityReportDownloadsGovulncheckLogBeforeReadingIt(t *testing.T) {
	workflow := readSecurityWorkflow(t)
	job, ok := workflow.Jobs["security-report"]
	if !ok {
		t.Fatal("security workflow has no security-report job")
	}
	if !slices.Contains(job.Needs, "dependency-audit") {
		t.Errorf("security-report needs = %v, want it to wait for dependency-audit", job.Needs)
	}
	if job.If != "always()" {
		t.Errorf("security-report if = %q, want always() so failed scans are still summarized", job.If)
	}
	download, summary := -1, -1
	for index, step := range job.Steps {
		switch {
		case strings.HasPrefix(step.Uses, "actions/download-artifact@") && step.With["name"] == "govulncheck-results":
			download = index
			if !pinnedActionRef.MatchString(step.Uses) {
				t.Errorf("download step uses %q, want a full commit SHA pin", step.Uses)
			}
			if step.ID != govulncheckDownloadID {
				t.Errorf("download step id = %q, want %q (the summary reads its outcome)", step.ID, govulncheckDownloadID)
			}
			if !step.ContinueOnError {
				t.Error("download step must continue on error: the artifact is missing when the audit fails before logging")
			}
			if path := step.With["path"]; path != "" && path != "." {
				t.Errorf("download path = %q, want the workspace root the summary reads", path)
			}
		case strings.Contains(step.Run, "govulncheck-results.txt"):
			summary = index
			if !strings.Contains(step.Run, "$GOVULNCHECK_DOWNLOAD") || !strings.Contains(step.Run, "$DEPENDENCY_AUDIT_RESULT") {
				t.Errorf("summary does not read the download outcome and audit result:\n%s", step.Run)
			}
		}
	}
	if download < 0 {
		t.Fatal("security-report never downloads the govulncheck-results artifact")
	}
	if summary < 0 {
		t.Fatal("security-report no longer summarizes govulncheck-results.txt")
	}
	if download > summary {
		t.Errorf("download step %d runs after the summary step %d that reads the log", download, summary)
	}
}

// TestSecurityReportDownloadsAllUploadedArtifacts ensures security-report
// declares minimal permissions, downloads every artifact uploaded by its
// upstream jobs with SHA-pinned continue-on-error steps before summarizing,
// wires every download outcome and job result via env, and parses JSON/SARIF
// structurally instead of using grep -c.
func TestSecurityReportDownloadsAllUploadedArtifacts(t *testing.T) {
	workflow := readSecurityWorkflow(t)
	reportJob, ok := workflow.Jobs["security-report"]
	if !ok {
		t.Fatal("security workflow has no security-report job")
	}
	if reportJob.Permissions["actions"] != "read" || len(reportJob.Permissions) != 1 {
		t.Errorf("security-report permissions = %v, want minimal {actions: read}", reportJob.Permissions)
	}

	type uploadedArtifact struct {
		jobName      string
		artifactName string
		filePath     string
	}
	var uploads []uploadedArtifact
	for _, needJobName := range reportJob.Needs {
		needJob, exists := workflow.Jobs[needJobName]
		if !exists {
			t.Errorf("security-report needs unknown job %q", needJobName)
			continue
		}
		for _, step := range needJob.Steps {
			if strings.HasPrefix(step.Uses, "actions/upload-artifact@") {
				uploads = append(uploads, uploadedArtifact{
					jobName:      needJobName,
					artifactName: step.With["name"],
					filePath:     step.With["path"],
				})
			}
		}
	}
	if len(uploads) == 0 {
		t.Fatal("upstream security jobs upload no artifacts")
	}

	summaryIndex := -1
	downloadsByArtifact := make(map[string]int)
	downloadIDByArtifact := make(map[string]string)
	for index, step := range reportJob.Steps {
		if strings.HasPrefix(step.Uses, "actions/download-artifact@") {
			name := step.With["name"]
			downloadsByArtifact[name] = index
			downloadIDByArtifact[name] = step.ID
			if !pinnedActionRef.MatchString(step.Uses) {
				t.Errorf("download step %q uses %q, want a full 40-char commit SHA pin", step.Name, step.Uses)
			}
			if step.ID == "" {
				t.Errorf("download step %q is missing an id for outcome wiring", step.Name)
			}
			if !step.ContinueOnError {
				t.Errorf("download step %q must set continue-on-error: true", step.Name)
			}
			if path := step.With["path"]; path != "" && path != "." {
				t.Errorf("download step %q path = %q, want workspace root", step.Name, path)
			}
		}
		if strings.Contains(step.Run, "GITHUB_STEP_SUMMARY") {
			summaryIndex = index
		}
	}
	if summaryIndex < 0 {
		t.Fatal("security-report has no step writing GITHUB_STEP_SUMMARY")
	}
	summaryStep := reportJob.Steps[summaryIndex]
	if strings.Contains(summaryStep.Run, "grep -c") {
		t.Error("security-report summary uses fragile grep -c; parse JSON/SARIF with jq instead")
	}

	envKeysByArtifact := map[string]struct{ download, result string }{
		"gitleaks-results":    {"GITLEAKS_DOWNLOAD", "SECRET_SCANNING_RESULT"},
		"gosec-results":       {"GOSEC_DOWNLOAD", "GOSEC_RESULT"},
		"trivy-results":       {"TRIVY_DOWNLOAD", "TRIVY_RESULT"},
		"govulncheck-results": {"GOVULNCHECK_DOWNLOAD", "DEPENDENCY_AUDIT_RESULT"},
	}
	for _, upload := range uploads {
		dlIndex, downloaded := downloadsByArtifact[upload.artifactName]
		if !downloaded {
			t.Errorf("security-report never downloads %q (%s) uploaded by %s; add an actions/download-artifact step before the summary", upload.artifactName, upload.filePath, upload.jobName)
			continue
		}
		if dlIndex > summaryIndex {
			t.Errorf("download step for %q runs at %d after summary step %d", upload.artifactName, dlIndex, summaryIndex)
		}
		if !strings.Contains(summaryStep.Run, upload.filePath) {
			t.Errorf("security-report summary never references downloaded file %q from %s", upload.filePath, upload.artifactName)
		}
		keys, ok := envKeysByArtifact[upload.artifactName]
		if !ok {
			t.Errorf("no summary env keys specified for %q", upload.artifactName)
			continue
		}
		wantEnv := map[string]string{
			keys.download: "${{ steps." + downloadIDByArtifact[upload.artifactName] + ".outcome }}",
			keys.result:   "${{ needs." + upload.jobName + ".result }}",
		}
		for name, want := range wantEnv {
			if got := summaryStep.Env[name]; got != want {
				t.Errorf("summary env %s = %q, want %q", name, got, want)
			}
		}
	}
}

var pinnedActionRef = regexp.MustCompile(`@[0-9a-f]{40}$`)

const govulncheckDownloadID = "govulncheck-log"
const actionsCancelled = "cancelled" //nolint:misspell // GitHub Actions spells this job result value with two Ls.

// govulncheckSummaryStep returns the summary step and checks that it receives
// the download outcome and the audit job result through its environment.
func govulncheckSummaryStep(t *testing.T) workflowStep {
	t.Helper()
	job := readSecurityWorkflow(t).Jobs["security-report"]
	for _, step := range job.Steps {
		if !strings.Contains(step.Run, "govulncheck-results.txt") {
			continue
		}
		wantEnv := map[string]string{
			"GOVULNCHECK_DOWNLOAD":    "${{ steps." + govulncheckDownloadID + ".outcome }}",
			"DEPENDENCY_AUDIT_RESULT": "${{ needs.dependency-audit.result }}",
		}
		for name, want := range wantEnv {
			if got := step.Env[name]; got != want {
				t.Errorf("summary env %s = %q, want %q", name, got, want)
			}
		}
		return step
	}
	t.Fatal("security-report has no step that reads govulncheck-results.txt")
	return workflowStep{}
}

func summaryScript(t *testing.T) (bash, script string) {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("the summary runs in the Linux Security workflow")
	}
	bash, err := exec.LookPath("bash")
	if err != nil {
		t.Skip("bash is unavailable")
	}
	if _, err := exec.LookPath("jq"); err != nil {
		t.Skip("jq is unavailable")
	}
	script = strings.ReplaceAll(govulncheckSummaryStep(t).Run, "${{ github.repository }}", "owner/repo")
	if strings.Contains(script, "${{") {
		t.Fatalf("summary script uses an expression the test does not substitute:\n%s", script)
	}
	return bash, script
}

// TestSecurityReportClassifiesGovulncheckResult runs the summary script the
// way the runner would and checks the Go Vulnerability Check line it writes.
func TestSecurityReportClassifiesGovulncheckResult(t *testing.T) {
	bash, script := summaryScript(t)
	const clean = "No vulnerabilities found.\n"
	for _, test := range []struct {
		name, download, audit, log string
		hasLog                     bool
		want                       string
	}{
		{name: "clean scan", download: "success", audit: "success", log: clean, hasLog: true, want: "✓ No Go vulnerabilities detected"},
		{name: "findings fail the audit", download: "success", audit: "failure", log: "Vulnerability #1: GO-0000-0000\n", hasLog: true, want: "⚠️ govulncheck reported vulnerabilities or failed (Dependency Audit: failure)"},
		{name: "failed audit with a clean line", download: "success", audit: "failure", log: clean, hasLog: true, want: "⚠️ govulncheck reported vulnerabilities or failed (Dependency Audit: failure)"},
		{name: "passing audit without the clean line", download: "success", audit: "success", log: "unexpected\n", hasLog: true, want: "⚠️ govulncheck passed (no called vulnerabilities) but printed no clean-scan line"},
		{name: "canceled audit leaves a log", download: "success", audit: actionsCancelled, log: clean, hasLog: true, want: "⚠️ Dependency Audit " + actionsCancelled + " - no govulncheck verdict"},
		{name: "skipped audit leaves a log", download: "success", audit: "skipped", log: clean, hasLog: true, want: "⚠️ Dependency Audit skipped - no govulncheck verdict"},
		{name: "missing artifact", download: "failure", audit: "failure", want: "⚠️ govulncheck log unavailable (Dependency Audit: failure)"},
		{name: "failed download leaves a file", download: "failure", audit: "success", log: clean, hasLog: true, want: "⚠️ govulncheck log unavailable (Dependency Audit: success)"},
		{name: "download succeeded without the file", download: "success", audit: "success", want: "⚠️ govulncheck log unavailable (Dependency Audit: success)"},
	} {
		t.Run(test.name, func(t *testing.T) {
			directory := t.TempDir()
			if test.hasLog {
				if err := os.WriteFile(filepath.Join(directory, "govulncheck-results.txt"), []byte(test.log), 0o600); err != nil {
					t.Fatal(err)
				}
			}
			summaryPath := filepath.Join(t.TempDir(), "summary.md")
			command := exec.CommandContext(t.Context(), bash, "--noprofile", "--norc", "-eo", "pipefail", "-c", script) // #nosec G204 -- test runs the repository workflow script
			command.Dir = directory
			command.Env = append(os.Environ(),
				"GITHUB_STEP_SUMMARY="+summaryPath,
				"GOVULNCHECK_DOWNLOAD="+test.download,
				"DEPENDENCY_AUDIT_RESULT="+test.audit,
			)
			if output, err := command.CombinedOutput(); err != nil {
				t.Fatalf("summary script failed: %v\n%s", err, output)
			}
			summary := readLog(t, summaryPath)
			_, section, found := strings.Cut(summary, "### Go Vulnerability Check\n")
			if !found {
				t.Fatalf("summary has no Go Vulnerability Check section:\n%s", summary)
			}
			if line, _, _ := strings.Cut(section, "\n"); !strings.HasPrefix(line, test.want) {
				t.Fatalf("Go Vulnerability Check line = %q, want prefix %q", line, test.want)
			}
		})
	}
}

func TestSecurityReportClassifiesJSONAndSARIFScanners(t *testing.T) {
	bash, script := summaryScript(t)

	const (
		cleanSARIF       = `{"runs":[{"tool":{"driver":{"rules":[{"id":"r1","defaultConfiguration":{"level":"error"}}]}},"results":[]}]}`
		findingSARIF     = `{"runs":[{"results":[{"ruleId":"secret-1"},{"ruleId":"secret-2"}]}]}`
		cleanGosecJSON   = `{"Issues":[],"Golang errors":{}}`
		findingGosecJSON = `{"Issues":[{"severity":"HIGH","rule_id":"G101"}]}`
	)

	scanners := []struct {
		heading     string
		file        string
		downloadEnv string
		resultEnv   string
		cleanBody   string
		findingBody string
		wantClean   string
		wantFinding string
		wantMissing string
		wantUnavail string
		wantCancel  string
		wantFailed0 string
	}{
		{
			heading:     "Secret Scanning",
			file:        "results.sarif",
			downloadEnv: "GITLEAKS_DOWNLOAD",
			resultEnv:   "SECRET_SCANNING_RESULT",
			cleanBody:   cleanSARIF,
			findingBody: findingSARIF,
			wantClean:   "- Leaks detected: 0\n✓ No secrets detected",
			wantFinding: "- Leaks detected: 2\n⚠️ Secrets detected - review gitleaks-results artifact",
			wantMissing: "⚠️ gitleaks-results report unavailable (Secret Scanning: failure)",
			wantUnavail: "⚠️ gitleaks-results report unreadable (Secret Scanning: success)",
			wantCancel:  "⚠️ Secret Scanning " + actionsCancelled + " - no verdict",
			wantFailed0: "- Leaks detected: 0\n⚠️ Secret Scanning reported failure with 0 parsed findings",
		},
		{
			heading:     "Go Security Analysis (gosec)",
			file:        "gosec-results.json",
			downloadEnv: "GOSEC_DOWNLOAD",
			resultEnv:   "GOSEC_RESULT",
			cleanBody:   cleanGosecJSON,
			findingBody: findingGosecJSON,
			wantClean:   "- Issues found: 0\n✓ No security issues detected",
			wantFinding: "- Issues found: 1\n⚠️ Security issues found - review gosec-results artifact",
			wantMissing: "⚠️ gosec-results report unavailable (Go Security Analysis: failure)",
			wantUnavail: "⚠️ gosec-results report unreadable (Go Security Analysis: success)",
			wantCancel:  "⚠️ Go Security Analysis " + actionsCancelled + " - no verdict",
			wantFailed0: "- Issues found: 0\n⚠️ Go Security Analysis reported failure with 0 parsed findings",
		},
		{
			heading:     "Vulnerability Scanning (Trivy)",
			file:        "trivy-results.sarif",
			downloadEnv: "TRIVY_DOWNLOAD",
			resultEnv:   "TRIVY_RESULT",
			cleanBody:   cleanSARIF,
			findingBody: findingSARIF,
			wantClean:   "- Issues found: 0\n✓ No vulnerabilities detected",
			wantFinding: "- Issues found: 2\n⚠️ Vulnerabilities detected - review trivy-results artifact",
			wantMissing: "⚠️ trivy-results report unavailable (Vulnerability Scanning: failure)",
			wantUnavail: "⚠️ trivy-results report unreadable (Vulnerability Scanning: success)",
			wantCancel:  "⚠️ Vulnerability Scanning " + actionsCancelled + " - no verdict",
			wantFailed0: "- Issues found: 0\n⚠️ Vulnerability Scanning reported failure with 0 parsed findings",
		},
	}

	for _, scanner := range scanners {
		type scanCase struct {
			name      string
			download  string
			jobResult string
			body      string
			writeFile bool
			want      string
			reject    string
		}
		cases := []scanCase{
			{name: "clean", download: "success", jobResult: "success", body: scanner.cleanBody, writeFile: true, want: scanner.wantClean},
			{name: "findings", download: "success", jobResult: "failure", body: scanner.findingBody, writeFile: true, want: scanner.wantFinding},
			{name: "missing artifact", download: "failure", jobResult: "failure", want: scanner.wantMissing},
			{name: "malformed json", download: "success", jobResult: "success", body: "{not-json", writeFile: true, want: scanner.wantUnavail},
			{name: "canceled job", download: "success", jobResult: actionsCancelled, body: scanner.cleanBody, writeFile: true, want: scanner.wantCancel},
			{name: "failed job with zero findings", download: "success", jobResult: "failure", body: scanner.cleanBody, writeFile: true, want: scanner.wantFailed0},
		}
		if scanner.resultEnv == "GOSEC_RESULT" {
			cases = append(cases,
				scanCase{
					name:      "successful job with analysis errors",
					download:  "success",
					jobResult: "success",
					body:      `{"Issues":[],"Golang errors":{"example.com/pkg":[{"error":"could not load package"}]}}`,
					writeFile: true,
					want:      "- Issues found: 0\n⚠️ Go Security Analysis incomplete due to analysis errors - review gosec-results artifact",
					reject:    "No security issues detected",
				},
				scanCase{
					name:      "findings with analysis errors",
					download:  "success",
					jobResult: "failure",
					body:      `{"Issues":[{"severity":"HIGH","rule_id":"G101"}],"Golang errors":{"example.com/pkg":[{"error":"could not load package"}]}}`,
					writeFile: true,
					want:      "- Issues found: 1\n⚠️ Go Security Analysis incomplete due to analysis errors - review gosec-results artifact",
					reject:    "No security issues detected",
				},
				scanCase{
					name:      "missing Issues array",
					download:  "success",
					jobResult: "success",
					body:      `{}`,
					writeFile: true,
					want:      scanner.wantUnavail,
					reject:    "No security issues detected",
				},
			)
		}
		for _, tc := range cases {
			t.Run(scanner.heading+"/"+tc.name, func(t *testing.T) {
				directory := t.TempDir()
				if tc.writeFile {
					if err := os.WriteFile(filepath.Join(directory, scanner.file), []byte(tc.body), 0o600); err != nil {
						t.Fatal(err)
					}
				}
				summaryPath := filepath.Join(t.TempDir(), "summary.md")
				command := exec.CommandContext(t.Context(), bash, "--noprofile", "--norc", "-eo", "pipefail", "-c", script) // #nosec G204 -- test runs the repository workflow script
				command.Dir = directory
				command.Env = append(os.Environ(),
					"GITHUB_STEP_SUMMARY="+summaryPath,
					"GITLEAKS_DOWNLOAD=failure",
					"SECRET_SCANNING_RESULT=failure",
					"GOSEC_DOWNLOAD=failure",
					"GOSEC_RESULT=failure",
					"TRIVY_DOWNLOAD=failure",
					"TRIVY_RESULT=failure",
					"GOVULNCHECK_DOWNLOAD=failure",
					"DEPENDENCY_AUDIT_RESULT=failure",
					scanner.downloadEnv+"="+tc.download,
					scanner.resultEnv+"="+tc.jobResult,
				)
				if output, runErr := command.CombinedOutput(); runErr != nil {
					t.Fatalf("summary script failed: %v\n%s", runErr, output)
				}
				summary := readLog(t, summaryPath)
				_, section, found := strings.Cut(summary, "### "+scanner.heading+"\n")
				if !found {
					t.Fatalf("summary missing %q section:\n%s", scanner.heading, summary)
				}
				block, _, _ := strings.Cut(section, "\n\n")
				if !strings.HasPrefix(block, tc.want) {
					t.Fatalf("%s section = %q, want prefix %q", scanner.heading, block, tc.want)
				}
				if tc.reject != "" && strings.Contains(block, tc.reject) {
					t.Errorf("%s section = %q, must not contain %q", scanner.heading, block, tc.reject)
				}
			})
		}
	}
}
