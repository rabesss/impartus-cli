package secrets

import (
	"net/url"
	"strings"
	"testing"
	"time"
	"unicode/utf8"
)

func TestRedactWithTokenRedactsMixedPercentEncodedViews(t *testing.T) {
	const token = "abc"
	for _, input := range []string{
		"https://host/a%62c/path",
		"https://host/path#unknown=a%62c",
		"https://host/%zz?unknown=a%62c",
		"upstream unknown=a%62c",
	} {
		got := RedactWithToken(input, token)
		if strings.Contains(got, token) || strings.Contains(got, "a%62c") {
			t.Fatalf("RedactWithToken(%q) leaked mixed-encoded token: %q", input, got)
		}
		if !strings.Contains(got, "REDACTED") {
			t.Fatalf("RedactWithToken(%q) = %q, want redaction marker", input, got)
		}
	}
}

func TestRedactWithTokenTreatsCredentialBytesAsCaseSensitive(t *testing.T) {
	t.Parallel()

	const token = "İ-token"
	for _, test := range []struct {
		name  string
		input string
		want  string
	}{
		{name: "exact unicode token", input: "prefix " + token + " suffix", want: "prefix REDACTED suffix"},
		{name: "different case remains distinct", input: "prefix i-token suffix", want: "prefix i-token suffix"},
	} {
		t.Run(test.name, func(t *testing.T) {
			got := RedactWithToken(test.input, token)
			if got != test.want {
				t.Fatalf("RedactWithToken(%q) = %q, want %q", test.input, got, test.want)
			}
			if !utf8.ValidString(got) {
				t.Fatalf("RedactWithToken(%q) returned invalid UTF-8: %q", test.input, got)
			}
		})
	}
}

func TestRedactWithTokenDecodesArbitraryJSONEscapeSpellings(t *testing.T) {
	t.Parallel()

	for _, test := range []struct {
		name  string
		token string
		input string
	}{
		{
			name:  "mixed unicode and slash escapes",
			token: "secret/&part",
			input: `upstream \u0073ecret\/\u0026part`,
		},
		{
			name:  "surrogate pair and escaped slash",
			token: "café/🔐",
			input: `upstream c\u0061f\u00e9\/\ud83d\udd10`,
		},
		{
			name:  "escaped quote and backslash",
			token: "quote\"slash\\tail",
			input: `upstream quote\u0022slash\\tail`,
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			got := RedactWithToken(test.input, test.token)
			if strings.Contains(got, test.token) || strings.Contains(got, test.input[len("upstream "):]) {
				t.Fatalf("RedactWithToken(%q) leaked JSON-spelled token: %q", test.input, got)
			}
			if !strings.Contains(got, "REDACTED") {
				t.Fatalf("RedactWithToken(%q) = %q, want redaction marker", test.input, got)
			}
		})
	}
}

func TestRedactWithTokenFailsClosedAfterPercentDecodeBudget(t *testing.T) {
	t.Parallel()

	const token = "deep-percent-secret"
	encoded := fullyPercentEncode(token)
	for index := 0; index < maxRawPercentDecodeDepth+4; index++ {
		encoded = strings.ReplaceAll(encoded, "%", "%25")
	}
	got := RedactWithToken("upstream payload="+encoded, token)
	if got != "REDACTED" {
		t.Fatalf("RedactWithToken() = %q, want fixed fail-safe marker", got)
	}
}

func TestRedactWithTokenFailsClosedBeforeLargeVariantScan(t *testing.T) {
	t.Parallel()

	value := strings.Repeat("safe-diagnostic ", maxEncodedTokenViewSize/len("safe-diagnostic ")+1)
	got := RedactWithToken(value, "small-secret")
	if got != "REDACTED" {
		t.Fatalf("RedactWithToken() = %q, want fixed fail-safe marker", got)
	}
}

func TestRedactWithTokenRedactsMixedDuplicateRepresentations(t *testing.T) {
	t.Parallel()

	const token = `mixed+"token`
	encoded := url.QueryEscape(token)
	jsonEncoded := jsonEscapeToken(token)
	input := "first=" + token + " second=" + encoded + " third=" + jsonEncoded
	got := RedactWithToken(input, token)
	for _, secret := range []string{token, encoded, jsonEncoded} {
		if strings.Contains(got, secret) {
			t.Fatalf("RedactWithToken() leaked representation %q: %q", secret, got)
		}
	}
	if strings.Count(got, "REDACTED") < 3 {
		t.Fatalf("RedactWithToken() = %q, want all mixed occurrences redacted", got)
	}
}

func TestReplaceJSONEscapedTokenAvoidsPerByteAllocations(t *testing.T) {
	const tokenLength = 4096
	token := strings.Repeat("x", tokenLength)
	input := strings.Repeat(`\u0078`, tokenLength)
	started := time.Now()
	got := replaceJSONEscapedToken(input, token)
	if elapsed := time.Since(started); elapsed > 500*time.Millisecond {
		t.Fatalf("replaceJSONEscapedToken() took %v on a bounded escaped value", elapsed)
	}
	if got != "REDACTED" {
		t.Fatalf("replaceJSONEscapedToken() = %q, want fixed marker", got)
	}
	allocs := testing.AllocsPerRun(5, func() {
		_ = replaceJSONEscapedToken(input, token)
	})
	if allocs > 100 {
		t.Fatalf("replaceJSONEscapedToken() allocated %.0f times, want bounded allocations", allocs)
	}
}

func TestTokenVariantsBoundsOversizedToken(t *testing.T) {
	token := strings.Repeat("x", 1<<20)
	variants := tokenVariants(token)
	if len(variants) != 1 || variants[0] != token {
		t.Fatalf("tokenVariants(1MiB token) returned %d expanded variants", len(variants))
	}
}

func TestRedactWithTokenOmitsOversizedJSONEncodedToken(t *testing.T) {
	token := strings.Repeat("x", maxTokenVariantInputSize+1) + "\n"
	encoded := jsonEscapeToken(token)
	got := RedactWithToken("upstream payload="+encoded, token)
	if got != "REDACTED" {
		t.Fatalf("RedactWithToken() = %q, want opaque marker for oversized credential", got)
	}
}
