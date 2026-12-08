package secrets

import (
	"errors"
	"fmt"
	"net/url"
	"strings"
	"testing"
	"time"
)

func TestScrubRedactsQuotedValuesForUnquotedSensitiveKeys(t *testing.T) {
	t.Parallel()

	for _, test := range []struct {
		name   string
		input  string
		secret string
		keep   string
	}{
		{name: "double quoted", input: `password = "p@ss w0rd"`, secret: `p@ss w0rd`},
		{name: "single quoted", input: "password='single quoted value'", secret: "single quoted value"},
		{name: "quoted newline", input: "password = \"line one\nline two\"", secret: "line one\nline two"},
		{name: "escaped quote", input: `password = "p\"ss w0rd"`, secret: `p\"ss w0rd`},
		{name: "colon with context", input: `token: "tok-one tok-two" failed`, secret: "tok-one tok-two", keep: "failed"},
		{name: "unterminated", input: `password = "open-one open-two`, secret: "open-one open-two"},
		{name: "authorization delimiter", input: `authorization = "custom-one & custom-two"`, secret: "custom-one custom-two"},
		{name: "nested assignment", input: `password = "pw-one token=pw-two" next=1`, secret: "pw-one pw-two", keep: "next=1"},
		{
			name:   "two assignments",
			input:  `password="pw-one pw-two" client_secret='cs-one cs-two' next=1`,
			secret: "pw-one pw-two cs-one cs-two",
			keep:   "next=1",
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			for _, got := range []string{
				Scrub(test.input),
				SanitizeError(errors.New("login failed: " + test.input)).Error(),
			} {
				// Check each word: a pass that redacts only the first word of a
				// quoted value still hides the complete value.
				for _, fragment := range strings.Fields(test.secret) {
					if strings.Contains(got, fragment) {
						t.Fatalf("Scrub(%q) = %q, leaked quoted value fragment %q", test.input, got, fragment)
					}
				}
				if !strings.Contains(got, "REDACTED") || !strings.Contains(got, test.keep) {
					t.Fatalf("Scrub(%q) = %q, want redaction that keeps %q", test.input, got, test.keep)
				}
			}
		})
	}
}

func TestScrubRedactsAdjacentQuotedAssignmentsWithoutSeparator(t *testing.T) {
	t.Parallel()

	// The closing quote of the first value is the only boundary before the
	// second key, and replacing the first value consumes it.
	for _, test := range []struct {
		name   string
		input  string
		secret string
	}{
		{name: "double quoted", input: `password="pw-one pw-two"sig="sig-one sig-two" next=1`, secret: "pw-one pw-two sig-one sig-two"},
		{name: "single quoted", input: `password='pw-one pw-two'sig='sig-one sig-two' next=1`, secret: "pw-one pw-two sig-one sig-two"},
		{name: "colon", input: `password: "pw-one pw-two"sig: "sig-one sig-two" next=1`, secret: "pw-one pw-two sig-one sig-two"},
		{
			name:   "three values",
			input:  `password="pw-one pw-two"sig="sig-one sig-two"token='tok-one tok-two' next=1`,
			secret: "pw-one pw-two sig-one sig-two tok-one tok-two",
		},
		{name: "authorization", input: `authorization="Custom au-one au-two"cookie="ck-one ck-two"&next=1`, secret: "au-one au-two ck-one ck-two"},
		{name: "unquoted second", input: `password="pw-one pw-two"sig=sig-one next=1`, secret: "pw-one pw-two sig-one"},
	} {
		t.Run(test.name, func(t *testing.T) {
			input := test.input
			for _, view := range []struct{ name, got string }{
				{"Scrub", Scrub(input)},
				{"SanitizeError", SanitizeError(errors.New("login failed: " + input)).Error()},
				{"SanitizeErrorWithCredentials", SanitizeErrorWithCredentials(errors.New("login failed: "+input), "unrelated-credential").Error()},
				{"query encoded", Scrub("next=" + url.QueryEscape(input))},
				{"path encoded", Scrub("next=" + url.PathEscape(input))},
			} {
				for _, fragment := range strings.Fields(test.secret) {
					if strings.Contains(view.got, fragment) {
						t.Fatalf("%s(%q) = %q, leaked quoted value fragment %q", view.name, input, view.got, fragment)
					}
				}
				if !strings.Contains(view.got, "REDACTED") || !strings.Contains(view.got, "next") {
					t.Fatalf("%s(%q) = %q, want redaction that keeps the context", view.name, input, view.got)
				}
			}
		})
	}

	// A key inside a quoted value is part of that value, not a new assignment.
	const nested = `password="pw-one sig=pw-two" next=1`
	if got, want := Scrub(nested), `password="REDACTED" next=1`; got != want {
		t.Fatalf("Scrub(%q) = %q, want %q", nested, got, want)
	}
}

func TestScrub_RedactsFreeFormCredentialAssignments(t *testing.T) {
	t.Parallel()

	for _, test := range []struct {
		name   string
		input  string
		secret string
	}{
		{name: "authorization header", input: "Authorization: Bearer body-secret", secret: "body-secret"},
		{name: "prefixed authorization header", input: "proxy error: Authorization: Bearer body-secret", secret: "body-secret"},
		{name: "auth equals", input: "upstream auth=body-secret failed", secret: "body-secret"},
		{name: "json auth", input: `{"auth":"body-secret"}`, secret: "body-secret"},
		{name: "json authorization", input: `{"authorization":"Bearer body-secret"}`, secret: "body-secret"},
		{name: "equals token", input: "upstream token=body-secret failed", secret: "body-secret"},
		{name: "equals key", input: "upstream key=body-secret failed", secret: "body-secret"},
		{name: "json token", input: `{"refresh_token":"body-secret"}`, secret: "body-secret"},
		{name: "json key", input: `{"key":"body-secret"}`, secret: "body-secret"},
		{name: "password colon", input: "password:body-secret", secret: "body-secret"},
		{name: "inline tight auth colon", input: "upstream auth:body-secret failed", secret: "body-secret"},
		{name: "inline spaced auth colon", input: "upstream auth: body-secret failed", secret: "body-secret"},
		{name: "inline short auth colon", input: "upstream auth: abc123 failed", secret: "abc123"},
		{name: "inline short bare token colon", input: "upstream token: z failed", secret: "z"},
		{name: "inline short token colon", input: "upstream access_token: z failed", secret: "z"},
		{name: "inline short api key colon", input: "upstream api-key: q failed", secret: "q"},
		{name: "inline short secret colon", input: "upstream secret: v failed", secret: "v"},
		{name: "inline short key colon", input: "upstream key: q7 failed", secret: "q7"},
		{name: "inline short password colon", input: "upstream password: hunter2 failed", secret: "hunter2"},
		{name: "line token colon", input: "token: body-secret", secret: "body-secret"},
		{name: "auth bearer", input: "upstream auth: Bearer body-secret", secret: "body-secret"},
		{name: "token bearer", input: "upstream token=Bearer body-secret", secret: "body-secret"},
		{name: "authorization digest", input: `Authorization: Digest username="alice", realm="lecture", response="digest-secret"`, secret: "digest-secret"},
		{name: "authorization negotiate", input: "Authorization: Negotiate negotiate-secret", secret: "negotiate-secret"},
		{name: "authorization aws", input: "authorization=AWS4-HMAC-SHA256 Credential=aws-secret SignedHeaders=host", secret: "aws-secret"},
		{name: "authorization custom", input: "authorization: Custom id=public; proof=custom-secret", secret: "custom-secret"},
		{name: "auth digest", input: `auth: Digest username="alice", response="digest-secret"`, secret: "digest-secret"},
		{name: "proxy authorization", input: "Proxy-Authorization: Custom proof=proxy-secret", secret: "proxy-secret"},
		{name: "x api key", input: "X-Api-Key: api-secret", secret: "api-secret"},
		{name: "json x api key", input: `{"x-api-key":"api-secret"}`, secret: "api-secret"},
		{name: "signature equals", input: "upstream signature=body-secret failed", secret: "body-secret"},
		{name: "short sig colon", input: "upstream sig: q failed", secret: "q"},
		{name: "json signature", input: `{"signature":"body-secret"}`, secret: "body-secret"},
	} {
		t.Run(test.name, func(t *testing.T) {
			got := Scrub(test.input)
			if strings.Contains(got, test.secret) || !strings.Contains(got, "REDACTED") {
				t.Fatalf("Scrub(%q) = %q", test.input, got)
			}
		})
	}
}

func TestScrub_RedactsQuotedKeysWithNonJSONValues(t *testing.T) {
	t.Parallel()

	for _, test := range []struct {
		input string
		want  string
	}{
		{input: `"token": bare-secret`, want: `"token": REDACTED`},
		{input: `"token"=equals-secret`, want: `"token"=REDACTED`},
		{input: `'token': single-secret`, want: `'token': REDACTED`},
		{input: `'token': 'quoted secret'`, want: `'token': 'REDACTED'`},
		{input: `"token ": "secret"`, want: `"token ": "REDACTED"`},
		{input: `'token ': 'secret'`, want: `'token ': 'REDACTED'`},
		{input: `"token": 'secret'`, want: `"token": 'REDACTED'`},
		{input: `'token': "secret"`, want: `'token': "REDACTED"`},
		{input: `"token"="secret"`, want: `"token"="REDACTED"`},
		{input: `"token": bearer s3cr3t`, want: `"token": REDACTED`},
	} {
		if got := Scrub(test.input); got != test.want {
			t.Fatalf("Scrub(%q) = %q, want %q", test.input, got, test.want)
		}
	}
}

func TestScrub_FreeFormCoverageTracksEverySensitiveQueryKey(t *testing.T) {
	t.Parallel()

	for key := range sensitiveParams {
		for _, input := range []string{
			fmt.Sprintf("upstream %s=body-secret failed", key),
			fmt.Sprintf("upstream %s: body-secret failed", key),
			fmt.Sprintf(`{"%s":"body-secret"}`, key),
		} {
			if got := Scrub(input); strings.Contains(got, "body-secret") || !strings.Contains(got, "REDACTED") {
				t.Fatalf("Scrub(%q) = %q for sensitive key %q", input, got, key)
			}
		}
	}
}

func TestScrub_RedactsMultipleAssignmentsWithoutDiscardingTheirKeys(t *testing.T) {
	t.Parallel()

	input := "token=secret-value refresh_token=refresh-value signature=signed-value"
	got := Scrub(input)
	for _, secret := range []string{"secret-value", "refresh-value", "signed-value"} {
		if strings.Contains(got, secret) {
			t.Fatalf("Scrub(%q) leaked %q: %q", input, secret, got)
		}
	}
	for _, key := range []string{"token=REDACTED", "refresh_token=REDACTED", "signature=REDACTED"} {
		if !strings.Contains(got, key) {
			t.Fatalf("Scrub(%q) lost diagnostic key %q: %q", input, key, got)
		}
	}
}

func TestScrub_PreservesPathDiagnostics(t *testing.T) {
	t.Parallel()

	for _, diagnostic := range []string{
		"open /etc/auth: no such file or directory",
		"open /etc/key: permission denied",
		"open /etc/token: no such file or directory",
	} {
		if got := Scrub(diagnostic); got != diagnostic {
			t.Fatalf("Scrub(%q) = %q", diagnostic, got)
		}
	}
}

func TestScrub_RedactsAmbiguousPasswordValueButPreservesContext(t *testing.T) {
	t.Parallel()

	const diagnostic = "login failed because password: expired"
	if got := Scrub(diagnostic); got != "login failed because password: REDACTED" {
		t.Fatalf("Scrub(%q) = %q", diagnostic, got)
	}
}

func TestScrub_RedactsAmbiguousParserTokenValueButPreservesContext(t *testing.T) {
	t.Parallel()

	const diagnostic = "decode failed: unexpected token: EOF"
	if got := Scrub(diagnostic); got != "decode failed: unexpected token: REDACTED" {
		t.Fatalf("Scrub(%q) = %q", diagnostic, got)
	}
}

func TestScrub_RedactsEncodedFreeFormAssignmentsWithoutKnownToken(t *testing.T) {
	t.Parallel()

	cases := []struct {
		name   string
		input  string
		secret string
		want   string
	}{
		{name: "encoded equals", input: "prefix token%3Dunknown-secret suffix", secret: "unknown-secret", want: "prefix token%3DREDACTED suffix"},
		{name: "lowercase delimiter hex", input: "prefix TOKEN%3dcase-secret suffix", secret: "case-secret", want: "prefix TOKEN%3dREDACTED suffix"},
		{name: "encoded authorization", input: "prefix authorization%3A%20Bearer%20authorization-secret suffix", secret: "authorization-secret", want: "prefix authorization%3A%20Bearer%20REDACTED suffix"},
		{name: "mixed encoded key", input: "prefix a%62ccess_token%3dmixed-secret suffix", secret: "mixed-secret", want: "prefix a%62ccess_token%3dREDACTED suffix"},
		{name: "double encoded delimiter", input: "prefix token%253Ddouble-secret suffix", secret: "double-secret", want: "prefix token%253DREDACTED suffix"},
		{name: "triple encoded delimiter", input: "prefix token%25253Dtriple-secret suffix", secret: "triple-secret", want: "prefix token%25253DREDACTED suffix"},
		{name: "json escaped key", input: `body {"access\u005ftoken":"json-key-secret"}`, secret: "json-key-secret", want: `body {"access\u005ftoken":"REDACTED"}`},
		{name: "json escaped value", input: `body {"token":"json\u002dvalue-secret"}`, secret: "json-value-secret", want: `body {"token":"REDACTED"}`},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			got := Scrub(test.input)
			if strings.Contains(got, test.secret) {
				t.Fatalf("Scrub(%q) leaked %q: %q", test.input, test.secret, got)
			}
			if !strings.Contains(got, "REDACTED") {
				t.Fatalf("Scrub(%q) = %q, want redaction marker", test.input, got)
			}
			if test.want != "" && got != test.want {
				t.Fatalf("Scrub(%q) = %q, want %q", test.input, got, test.want)
			}
		})
	}

	const deepSecret = "too-deep-secret"
	deep := "token%2525253D" + deepSecret
	if got := Scrub("prefix " + deep + " suffix"); strings.Contains(got, deepSecret) {
		t.Fatalf("Scrub() leaked credential after decode budget: %q", got)
	}
	mixed := "token%3Dknown-secret token%2525253D" + deepSecret
	if got := Scrub(mixed); strings.Contains(got, deepSecret) {
		t.Fatalf("Scrub() leaked a deeper credential beside a redacted one: %q", got)
	}
	deeperDelimiter := "%3D"
	for index := 0; index < maxCredentialDecodeDepth+2; index++ {
		deeperDelimiter = strings.ReplaceAll(deeperDelimiter, "%", "%25")
	}
	if got := Scrub("prefix token" + deeperDelimiter + deepSecret + " suffix"); strings.Contains(got, deepSecret) {
		t.Fatalf("Scrub() leaked credential beyond the decode budget: %q", got)
	}
}

func TestScrub_RedactsPercentEncodedNestedJSONAssignment(t *testing.T) {
	t.Parallel()

	const secret = "nested-json-secret"
	nested := url.QueryEscape(`{"token":"` + secret + `"}`)
	input := "redirect next=" + nested
	got := Scrub(input)
	if strings.Contains(got, secret) {
		t.Fatalf("Scrub(%q) leaked nested JSON credential: %q", input, got)
	}
	if !strings.Contains(got, "REDACTED") {
		t.Fatalf("Scrub(%q) = %q, want redaction marker", input, got)
	}
	want := "redirect next=" + url.QueryEscape(`{"token":"REDACTED"}`)
	if got != want {
		t.Fatalf("Scrub(%q) = %q, want %q", input, got, want)
	}
}

func TestScrub_RedactsFormatObfuscatedCredentialKey(t *testing.T) {
	t.Parallel()

	for _, input := range []string{
		"to\u200bken=zero-width-secret",
		"access\u2060_token: word-joiner-secret",
		`{"to\u200bken":"json-zero-width-secret"}`,
	} {
		got := Scrub(input)
		for _, secret := range []string{"zero-width-secret", "word-joiner-secret", "json-zero-width-secret"} {
			if strings.Contains(got, secret) {
				t.Fatalf("Scrub(%q) leaked %q: %q", input, secret, got)
			}
		}
		if !strings.Contains(got, "REDACTED") {
			t.Fatalf("Scrub(%q) = %q, want redaction marker", input, got)
		}
	}
}

func TestScrubRejectsOversizedDiagnosticsBeforeScanning(t *testing.T) {
	t.Parallel()

	input := strings.Repeat("safe diagnostic ", maxScrubInputSize/len("safe diagnostic ")+1)
	started := time.Now()
	got := Scrub(input)
	if elapsed := time.Since(started); elapsed > 500*time.Millisecond {
		t.Fatalf("Scrub() took %v on oversized diagnostic", elapsed)
	}
	if got != "REDACTED" {
		t.Fatalf("Scrub() = %q, want fixed fail-safe marker", got)
	}
}

func TestCanonicalCredentialScanStaysLinearOnOverlappingValues(t *testing.T) {
	// Adjacent obfuscated assignments can share one unbroken value, and each
	// delimiter used to rescan it to the end of the input. Compare each hostile
	// input with a benign one of similar size and delimiter count: the quadratic
	// scan was a hundred to a few thousand times slower. The linear scan stays
	// within a few times, except escaped quoted keys, which look back for their
	// opening quote as far as the key budget at every delimiter and so run a few
	// tens of times slower. The bound sits between the two, with room for
	// scheduler noise on a loaded machine and for -race.
	for _, test := range overlappingAssignmentInputs(8000) {
		t.Run(test.name, func(t *testing.T) {
			hostile := fastestCanonicalScan(test.hostile)
			benign := fastestCanonicalScan(test.benign)
			if limit := 20*benign + 150*time.Millisecond; hostile > limit {
				t.Fatalf("canonical scan took %v on hostile input, want at most %v (benign input took %v)", hostile, limit, benign)
			}
		})
	}
	// Bounding the scan must not change what is redacted. Shorter inputs of the
	// same shape keep the full Scrub quick under -race.
	for _, test := range overlappingAssignmentInputs(400) {
		if got := Scrub(test.hostile); strings.Contains(got, "X") {
			t.Errorf("%s: Scrub() left the trailing credential visible: %q", test.name, got[max(0, len(got)-32):])
		}
	}
}

type overlappingAssignmentInput struct {
	name    string
	hostile string
	benign  string
}

func overlappingAssignmentInputs(repeats int) []overlappingAssignmentInput {
	return []overlappingAssignmentInput{
		{"unbroken values", strings.Repeat("s\u200big=", repeats) + "X", strings.Repeat("s\u200big=X ", repeats)},
		{"authorization values", strings.Repeat("a\u200buth=", repeats) + "X", strings.Repeat("a\u200buth=X&", repeats)},
		{"authorization credentials", strings.Repeat("a\u200buth=Basic\u00a0", repeats/2) + "X", strings.Repeat("a\u200buth=Basic X&", repeats/2)},
		{"quoted keys", `"` + strings.Repeat(`x\"=`, repeats/2) + "X", strings.Repeat(`"x"=X `, repeats/2)},
	}
}

func fastestCanonicalScan(value string) time.Duration {
	fastest := time.Duration(1<<63 - 1)
	for range 5 {
		started := time.Now()
		canonicalCredentialValueRanges(value)
		fastest = min(fastest, time.Since(started))
	}
	return fastest
}
