package secrets

import (
	"errors"
	"net/url"
	"strings"
	"testing"
)

func TestIsSensitiveQueryKeyUsesBoundedCanonicalization(t *testing.T) {
	t.Parallel()

	for _, key := range []string{
		"token",
		`to\u006ben`,
		"to\u200bken",
		fullyPercentEncode("token"),
	} {
		if !IsSensitiveQueryKey(key) {
			t.Fatalf("IsSensitiveQueryKey(%q) = false, want sensitive", key)
		}
	}

	deepTokenKey := "token"
	for index := 0; index < 5; index++ {
		deepTokenKey = fullyPercentEncode(deepTokenKey)
	}
	if !IsSensitiveQueryKey(deepTokenKey) {
		t.Fatalf("IsSensitiveQueryKey() = false for deeply encoded token key")
	}
	rawQueryKey := "token"
	for index := 0; index < 4; index++ {
		rawQueryKey = fullyPercentEncode(rawQueryKey)
	}
	parsedQuery, err := url.ParseQuery(rawQueryKey + "=query-secret&course=1")
	if err != nil {
		t.Fatalf("url.ParseQuery() error = %v", err)
	}
	for key := range parsedQuery {
		if key == "course" && IsSensitiveQueryKey(key) {
			t.Fatal("IsSensitiveQueryKey() classified safe policy query key as sensitive")
		}
		if key != "course" && !IsSensitiveQueryKey(key) {
			t.Fatalf("IsSensitiveQueryKey(%q) = false after raw query parsing", key)
		}
	}

	for _, key := range []string{"course", `co\u0075rse`, "co\u200b urse"} {
		if IsSensitiveQueryKey(key) {
			t.Fatalf("IsSensitiveQueryKey(%q) = true, want ordinary key preserved", key)
		}
	}
	deepSafeKey := "course"
	for index := 0; index < 4; index++ {
		deepSafeKey = fullyPercentEncode(deepSafeKey)
	}
	if IsSensitiveQueryKey(deepSafeKey) {
		t.Fatalf("IsSensitiveQueryKey() = true for deeply encoded ordinary key")
	}
}

func TestScrubError_StripsEmbeddedURLs(t *testing.T) {
	wrapped := &url.Error{Op: "Get", URL: "https://host/x?token=leak", Err: errors.New("dial: refused")}
	got := ScrubError(wrapped)
	if strings.Contains(got, "leak") {
		t.Errorf("ScrubError leaked embedded token: %q", got)
	}
	if !strings.Contains(got, "REDACTED") {
		t.Errorf("ScrubError should redact embedded token, got %q", got)
	}
}

func TestScrubWithEvidenceCountsCredentialWhoseValueContainsRedactionMarker(t *testing.T) {
	got, evidence := ScrubWithEvidence("token=hunter2REDACTEDc")
	if got != "token=REDACTED" {
		t.Fatalf("ScrubWithEvidence() = %q, want token=REDACTED", got)
	}
	if evidence.Count() != 1 {
		t.Fatalf("ScrubWithEvidence() evidence count = %d, want 1", evidence.Count())
	}
}

func TestRedactionEvidenceDetectsValuesThatRemainVisible(t *testing.T) {
	normalize := func(value string) string { return strings.TrimPrefix(value, "ansi:") }
	evidence := RedactionEvidence{values: []string{"ansi:secret"}}
	if !evidence.HasVisibleValueIn("prefix secret suffix", normalize) {
		t.Fatal("visible credential was not detected")
	}
	if evidence.HasVisibleValueIn("prefix REDACTED suffix", normalize) {
		t.Fatal("redacted credential was treated as visible")
	}
}

func TestRedactionEvidenceRequiresBoundariesForShortValues(t *testing.T) {
	normalize := func(value string) string { return value }
	evidence := RedactionEvidence{values: []string{"0", "ab"}}
	if evidence.HasVisibleValueIn("failed 404 near cabinet", normalize) {
		t.Fatal("short credential substrings inside unrelated words were treated as visible")
	}
	if !evidence.HasVisibleValueIn("token=0", normalize) {
		t.Fatal("boundary-delimited one-character credential was not detected")
	}
	if !evidence.HasVisibleValueIn("sig=ab", normalize) {
		t.Fatal("boundary-delimited two-character credential was not detected")
	}
}
