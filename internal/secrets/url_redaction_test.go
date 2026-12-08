package secrets

import (
	"fmt"
	"net/url"
	"strings"
	"testing"
	"time"
)

func TestRedactURL_RedactsKnownSensitiveParams(t *testing.T) {
	cases := []string{
		"https://host/fetchvideo?ttid=1&token=secret&type=index.m3u8",
		"https://host/path?access_token=abc&keep=1",
		"https://host/path?signature=deadbeef",
		"https://host/path?api_key=k&KEY=K",
	}
	for _, in := range cases {
		got := RedactURL(in)
		// Multi-char secret values must never survive redaction.
		for _, secret := range []string{"secret", "abc", "deadbeef"} {
			if strings.Contains(got, secret) {
				t.Errorf("RedactURL(%q) leaked secret %q: %s", in, secret, got)
			}
		}
		if !strings.Contains(got, "REDACTED") {
			t.Errorf("RedactURL(%q) should contain REDACTED, got %q", in, got)
		}
	}
}

func TestRedactURL_RedactsAuthorizationQueryAlias(t *testing.T) {
	for _, rawURL := range []string{
		"https://host/path?authorization=Bearer+secret-token",
		"https://host/path?Authorization=secret-token",
		"https://host/%zz?%61uthorization=Bearer%20secret-token&keep=a%2Fb",
		"https://host/path?x-api-key=secret-token",
		"https://host/path?refresh_token=secret-token",
		"https://host/path?client_secret=secret-token",
		"https://host/path?password=secret-token",
	} {
		got := RedactURL(rawURL)
		if strings.Contains(got, "secret-token") {
			t.Errorf("RedactURL(%q) leaked authorization query credential: %s", rawURL, got)
		}
		if !strings.Contains(got, "REDACTED") {
			t.Errorf("RedactURL(%q) should contain REDACTED, got %q", rawURL, got)
		}
	}
}

func TestRedactURL_RedactsAssignmentAliasesInQuery(t *testing.T) {
	for _, key := range []string{
		"api-key", "apikey", "xapikey", "proxy-authorization", "set_cookie",
		"access-token", "refresh-token", "client-secret",
	} {
		rawURL := "https://host/path?" + key + "=alias-secret&keep=1"
		got := RedactURL(rawURL)
		if strings.Contains(got, "alias-secret") {
			t.Fatalf("RedactURL(%q) leaked alias credential: %q", rawURL, got)
		}
		if !strings.Contains(got, "REDACTED") {
			t.Fatalf("RedactURL(%q) = %q, want redaction marker", rawURL, got)
		}
	}
}

func TestRedactURL_CanonicalizesObfuscatedSensitiveQueryKeys(t *testing.T) {
	t.Parallel()

	for _, rawURL := range []string{
		`https://host/path?to\u006ben=json-key-secret&keep=1`,
		"https://host/path?to\u200bken=format-key-secret&keep=1",
		`https://host/path?to%5Cu006ben=encoded-json-key-secret&keep=1`,
	} {
		got := RedactURL(rawURL)
		for _, secret := range []string{"json-key-secret", "format-key-secret", "encoded-json-key-secret"} {
			if strings.Contains(got, secret) {
				t.Fatalf("RedactURL(%q) leaked obfuscated query credential %q: %q", rawURL, secret, got)
			}
		}
		if !strings.Contains(got, "REDACTED") || !strings.Contains(got, "keep=1") {
			t.Fatalf("RedactURL(%q) = %q, want redaction marker and safe context", rawURL, got)
		}
	}
}

func TestRedactURLWithToken_RedactsDirectUnknownCredential(t *testing.T) {
	const token = "direct-url-token"
	rawURL := "https://host/path?unknown=" + token + "&keep=1"
	got := RedactURLWithToken(rawURL, token)
	if strings.Contains(got, token) {
		t.Fatalf("RedactURLWithToken(%q) leaked token: %q", rawURL, got)
	}
	if !strings.Contains(got, "REDACTED") || !strings.Contains(got, "keep=1") {
		t.Fatalf("RedactURLWithToken(%q) = %q, want marker and safe context", rawURL, got)
	}
}

func TestRedactURL_ScrubsDecodedNestedAssignmentInNonSensitiveValue(t *testing.T) {
	rawURL := "https://host/path?next=token%3DSECRET%26done%3D1"
	got := RedactURL(rawURL)
	if strings.Contains(got, "SECRET") {
		t.Fatalf("RedactURL(%q) leaked decoded nested credential: %q", rawURL, got)
	}
	if !strings.Contains(got, "REDACTED") || !strings.Contains(got, "done%3D1") {
		t.Fatalf("RedactURL(%q) = %q, want nested marker and safe context", rawURL, got)
	}
}

func TestRedactURL_MalformedFallbackStripsAllUserinfoForms(t *testing.T) {
	for _, rawURL := range []string{
		"https://username@host/%zz",
		"https://:password@host/%zz",
		"https://username:@host/%zz",
		"https://username%3Apassword@host/%zz",
		"https://%3Apassword@host/%zz",
	} {
		got := RedactURL(rawURL)
		for _, secret := range []string{"username", "password", "%3A", "@"} {
			if strings.Contains(strings.ToLower(got), strings.ToLower(secret)) {
				t.Fatalf("RedactURL(%q) leaked userinfo %q: %q", rawURL, secret, got)
			}
		}
		if !strings.Contains(got, "https://host/") {
			t.Fatalf("RedactURL(%q) lost safe URL context: %q", rawURL, got)
		}
	}
}

func TestRedactURL_MalformedFallbackRedactsNestedPercentEncodedCredential(t *testing.T) {
	const secret = "malformed-nested-secret"
	nested := url.QueryEscape("https://inner.example.test/cb?next=%61ccess_token%3D" + secret)
	rawURL := "https://host/%zz?next=" + nested
	got := RedactURL(rawURL)
	if strings.Contains(got, secret) {
		t.Fatalf("RedactURL(%q) leaked nested credential: %q", rawURL, got)
	}
	if !strings.Contains(got, "REDACTED") {
		t.Fatalf("RedactURL(%q) = %q, want redaction marker", rawURL, got)
	}
}

func TestRedactURL_MalformedFallbackFailsClosedAfterPercentDecodeBudget(t *testing.T) {
	const secret = "too-deep-malformed-secret"
	nested := "https://inner.example.test/cb?token=" + secret
	for index := 0; index <= maxRawPercentDecodeDepth; index++ {
		nested = url.QueryEscape(nested)
	}
	rawURL := "https://host/%zz?next=" + nested
	if _, err := url.Parse(rawURL); err == nil {
		t.Skip("precondition failed: url.Parse unexpectedly accepted malformed URL")
	}
	if got := RedactURL(rawURL); got != "REDACTED" {
		t.Fatalf("RedactURL() = %q, want opaque marker after decode budget", got)
	}
}

func TestRedactURL_ScrubsAllEmbeddedURLCandidatesIncludingFirst(t *testing.T) {
	t.Parallel()

	first := "https://first.example.test/cb?token=first-embedded-secret"
	second := "https://second.example.test/cb?token=second-embedded-secret"
	// The malformed outer URL forces the raw decoder path. Both nested URLs
	// become adjacent candidates after one decode, which previously skipped the
	// first candidate and returned after sanitizing only the later one.
	raw := "https://outer.example.test/%zz?next=" + url.QueryEscape(first+" "+second)
	got := RedactURL(raw)
	for _, secret := range []string{"first-embedded-secret", "second-embedded-secret"} {
		if strings.Contains(got, secret) {
			t.Fatalf("RedactURL(%q) leaked embedded URL credential %q: %q", raw, secret, got)
		}
	}
	if !strings.Contains(got, "REDACTED") {
		t.Fatalf("RedactURL(%q) = %q, want marker", raw, got)
	}
}

func TestScrub_ScrubsUppercaseHTTPSCredentials(t *testing.T) {
	t.Parallel()

	input := "upstream HTTPS://user:upper-user-secret@host/path?token=upper-query-secret"
	got := Scrub(input)
	for _, secret := range []string{"upper-user-secret", "upper-query-secret", "user:"} {
		if strings.Contains(got, secret) {
			t.Fatalf("Scrub(%q) leaked %q: %q", input, secret, got)
		}
	}
	if !strings.Contains(got, "REDACTED") {
		t.Fatalf("Scrub(%q) = %q, want marker", input, got)
	}
}

func TestRedactURL_StripsRepeatedUserinfo(t *testing.T) {
	const rawURL = "https://first-user@second-user@host/path"
	got := RedactURL(rawURL)
	if got != "https://host/path" {
		t.Fatalf("RedactURL(%q) = %q, want final host without userinfo", rawURL, got)
	}
}

func TestRedactURL_RedactsMixedAndDoubleEncodedDelimiters(t *testing.T) {
	const secret = "encoded-delimiter-secret"
	for _, rawURL := range []string{
		"https://host/%zz?%74oken%253D" + secret,
		"https://host/path#%74oken%3D" + secret,
		"https://host/path#%3F%61%62ccess_token%3D" + secret,
	} {
		got := RedactURL(rawURL)
		if strings.Contains(got, secret) {
			t.Fatalf("RedactURL(%q) leaked encoded credential: %q", rawURL, got)
		}
		if !strings.Contains(got, "REDACTED") {
			t.Fatalf("RedactURL(%q) = %q, want redaction marker", rawURL, got)
		}
	}
}

func TestRedactURL_RedactsCredentialFragments(t *testing.T) {
	for _, rawURL := range []string{
		"https://host/path#token=fragsecret",
		"https://host/path#access_token=fragsecret",
		"https://host/path#%74%6f%6b%65%6e=fragsecret",
		"https://host/path#token%3Dfragsecret",
		"https://host/path#token%253Dfragsecret",
		"https://host/%zz#token=fragsecret",
		"https://host/%zz#token%3Dfragsecret",
	} {
		got := RedactURL(rawURL)
		if strings.Contains(got, "fragsecret") {
			t.Fatalf("RedactURL(%q) leaked fragment credential: %q", rawURL, got)
		}
		if !strings.Contains(got, "REDACTED") {
			t.Fatalf("RedactURL(%q) = %q, want redaction marker", rawURL, got)
		}
	}
	if got := RedactURL("https://host/path#token=fragsecret&keep=1"); got != "https://host/path#token=REDACTED&keep=1" {
		t.Fatalf("RedactURL() lost safe fragment context: %q", got)
	}
}

func TestRedactURLWithTokenRedactsUnknownEncodedQueryCredential(t *testing.T) {
	const token = "Bearer secret+a&b=c?/"
	encodedQueryToken := url.QueryEscape(token)
	encodedPathToken := url.PathEscape(token)
	for _, rawURL := range []string{
		"https://host/path?unknown=" + encodedQueryToken + "&keep=1",
		"https://host/%zz?unknown=" + encodedPathToken + "&keep=1",
	} {
		t.Run(rawURL, func(t *testing.T) {
			got := RedactURLWithToken(rawURL, token)
			for _, secret := range []string{token, strings.TrimPrefix(token, "Bearer "), encodedQueryToken, encodedPathToken} {
				if strings.Contains(got, secret) {
					t.Fatalf("RedactURLWithToken(%q) leaked %q: %q", rawURL, secret, got)
				}
			}
			if !strings.Contains(got, "REDACTED") {
				t.Fatalf("RedactURLWithToken(%q) = %q, want redaction marker", rawURL, got)
			}
		})
	}
}

func TestRedactURLWithTokenRedactsFullyAndDoublyEncodedUnknownCredential(t *testing.T) {
	const token = "secret+a&b=c?/"
	encodedToken := fullyPercentEncode(token)
	doubleEncodedToken := fullyPercentEncode(encodedToken)
	doubleQueryEncodedToken := url.QueryEscape(url.QueryEscape(token))
	cases := []struct {
		name  string
		query string
	}{
		{name: "fully percent encoded", query: encodedToken},
		{name: "double fully percent encoded", query: doubleEncodedToken},
		{name: "double query encoded", query: doubleQueryEncodedToken},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			for _, rawURL := range []string{
				"https://host/path?unknown=" + tc.query + "&keep=1",
				"https://host/%zz?unknown=" + tc.query + "&keep=1",
				"https://host/path?unknown=" + tc.query + "&bad=x%zz",
			} {
				got := RedactURLWithToken(rawURL, token)
				for _, secret := range []string{token, encodedToken, doubleEncodedToken, doubleQueryEncodedToken} {
					if strings.Contains(got, secret) {
						t.Fatalf("RedactURLWithToken(%q) leaked %q: %q", rawURL, secret, got)
					}
				}
				if !strings.Contains(got, "REDACTED") {
					t.Fatalf("RedactURLWithToken(%q) = %q, want redaction marker", rawURL, got)
				}
			}
		})
	}
}

func fullyPercentEncode(value string) string {
	const hex = "0123456789ABCDEF"
	var encoded strings.Builder
	encoded.Grow(len(value) * 3)
	for index := 0; index < len(value); index++ {
		encoded.WriteByte('%')
		encoded.WriteByte(hex[value[index]>>4])
		encoded.WriteByte(hex[value[index]&0x0f])
	}
	return encoded.String()
}

func TestRedactURL_Passthrough(t *testing.T) {
	// Empty input is returned unchanged; a URL with no sensitive params keeps
	// its (non-secret) query values intact.
	if got := RedactURL(""); got != "" {
		t.Errorf("RedactURL(\"\") = %q, want empty", got)
	}
	got := RedactURL("https://host/path?keep=1&other=2")
	if !strings.Contains(got, "keep=1") || !strings.Contains(got, "other=2") {
		t.Errorf("RedactURL should preserve non-sensitive params, got %q", got)
	}
}

func TestScrubPreservesCredentialFreeURLsByteForByte(t *testing.T) {
	t.Parallel()

	const input = "retry https://example.com/path?tokenquerysecret after refresh"
	if got := Scrub(input); got != input {
		t.Fatalf("Scrub(%q) = %q, want byte-for-byte preservation", input, got)
	}
}

func TestScrubURLHelpersStayEquivalent(t *testing.T) {
	t.Parallel()

	for _, input := range []string{
		"",
		"retry https://example.com/path?tokenquerysecret after refresh",
		"https://example.com/path?token=url-secret&keep=1",
		"https://alice:password@example.com/path",
		"nested https://example.com/?next=https%3A%2F%2Finner.example%2F%3Ftoken%3Dnested-secret",
	} {
		if got, want := ScrubURLs(input), ScrubCredentialURLs(input); got != want {
			t.Fatalf("URL scrub helpers disagree for %q: ScrubURLs = %q, ScrubCredentialURLs = %q", input, got, want)
		}
	}
}

func TestScrubCredentialURLsWithEvidenceCountsUserinfoWithoutMarkerText(t *testing.T) {
	got, evidence := ScrubCredentialURLsWithEvidence("https://user:password@example.com/path")
	if got != "https://example.com/path" {
		t.Fatalf("ScrubCredentialURLsWithEvidence() = %q", got)
	}
	if evidence.Count() != 1 {
		t.Fatalf("ScrubCredentialURLsWithEvidence() evidence count = %d, want 1", evidence.Count())
	}
}

func TestURLRedactionRejectsOversizedInputBeforeScanning(t *testing.T) {
	input := "https://host/path?token=oversized-secret&padding=" +
		strings.Repeat("x", maxScrubInputSize)
	started := time.Now()
	if got := RedactURL(input); got != "REDACTED" {
		t.Fatalf("RedactURL() = %q, want fixed fail-safe marker", got)
	}
	if got, evidence := ScrubCredentialURLsWithEvidence(input); got != "REDACTED" || evidence.Count() != 0 {
		t.Fatalf("ScrubCredentialURLsWithEvidence() = (%q, %d), want fixed marker and no evidence", got, evidence.Count())
	}
	if elapsed := time.Since(started); elapsed > 500*time.Millisecond {
		t.Fatalf("direct URL redaction took %v on oversized input", elapsed)
	}
	allocs := testing.AllocsPerRun(20, func() {
		_ = RedactURL(input)
		_, _ = ScrubCredentialURLsWithEvidence(input)
	})
	if allocs > 0 {
		t.Fatalf("oversized URL redaction allocated %.0f times, want no scanning allocations", allocs)
	}
}

// TestRedactURL_MalformedURLStillRedacts closes the parse-failure gap: when
// url.Parse rejects a tokenized URL (e.g. an invalid percent escape), the raw
// string must still have its sensitive params scrubbed rather than returned
// verbatim.
func TestRedactURL_MalformedURLStillRedacts(t *testing.T) {
	const secret = "zz-secret"
	// "%zz" is an invalid percent-escape: url.Parse rejects this URL.
	raw := "https://host/%zz?token=" + secret + "&keep=1"
	if _, err := url.Parse(raw); err == nil { //nolint:staticcheck // SA1007: intentionally invalid URL to exercise the parse-failure redaction path
		t.Skip("precondition failed: url.Parse unexpectedly accepted the malformed URL")
	}
	got := RedactURL(raw)
	if strings.Contains(got, secret) {
		t.Errorf("RedactURL leaked token on unparseable URL: %q", got)
	}
	if !strings.Contains(got, "token=REDACTED") {
		t.Errorf("RedactURL should mark token REDACTED on unparseable URL, got %q", got)
	}
	if !strings.Contains(got, "keep=1") {
		t.Errorf("RedactURL should preserve non-sensitive params, got %q", got)
	}
}

func TestRedactURL_MalformedQueryStillPreservesOtherParameters(t *testing.T) {
	const secret = "malformed-query-secret"
	raw := "https://host/path?authorization=Bearer%20" + secret + "&keep=1%2F2%zz"
	got := RedactURL(raw)
	if strings.Contains(got, secret) {
		t.Errorf("RedactURL leaked malformed-query credential: %q", got)
	}
	if !strings.Contains(got, "authorization=REDACTED") {
		t.Errorf("RedactURL should mark malformed-query credential, got %q", got)
	}
	if !strings.Contains(got, "keep=1%2F2%zz") {
		t.Errorf("RedactURL should preserve unrelated malformed query data, got %q", got)
	}
}

func TestRedactURLRedactsSemicolonCredentialDelimiter(t *testing.T) {
	for _, rawURL := range []string{
		"https://host/path?keep=1;token=semicolon-secret",
		"https://host/%zz?keep=1;authorization=Bearer%20semicolon-secret",
	} {
		got := RedactURL(rawURL)
		if strings.Contains(got, "semicolon-secret") {
			t.Fatalf("RedactURL(%q) leaked semicolon-delimited credential: %q", rawURL, got)
		}
		if !strings.Contains(got, "REDACTED") {
			t.Fatalf("RedactURL(%q) = %q, want redaction marker", rawURL, got)
		}
	}
}

func TestRedactURLBoundsNestedFragmentWork(t *testing.T) {
	fragment := "token=fragment-secret"
	for index := 0; index < 200; index++ {
		fragment = "next=https://host/path#" + url.QueryEscape(fragment)
	}
	rawURL := "https://host/path#" + fragment
	started := time.Now()
	got := RedactURL(rawURL)
	if elapsed := time.Since(started); elapsed > 500*time.Millisecond {
		t.Fatalf("RedactURL() took %v on nested fragment", elapsed)
	}
	if strings.Contains(got, "fragment-secret") {
		t.Fatalf("RedactURL() leaked nested fragment secret: %q", got)
	}
}

func TestScrubEmbeddedURLsFailsClosedAfterCandidateBudget(t *testing.T) {
	t.Parallel()

	parts := make([]string, maxEmbeddedURLCandidates+1)
	for index := range parts {
		parts[index] = fmt.Sprintf("https://host-%d.test/path?token=embedded-secret-%d", index, index)
	}
	input := strings.Join(parts, " ")
	started := time.Now()
	got, _ := scrubEmbeddedURLsWithEvidence(input, 0)
	if elapsed := time.Since(started); elapsed > 500*time.Millisecond {
		t.Fatalf("scrubEmbeddedURLsWithEvidence() took %v on many candidates", elapsed)
	}
	if got != "REDACTED" {
		t.Fatalf("scrubEmbeddedURLsWithEvidence() = %q, want fixed fail-safe marker", got)
	}
}

// TestRedactURL_StripsBasicAuthUserinfo closes the userinfo leak: HTTP
// basic-auth credentials (user:pass@) must be stripped, not passed through.
func TestRedactURL_StripsBasicAuthUserinfo(t *testing.T) {
	const password = "basic-auth-password"
	in := "https://alice:" + password + "@host/path?keep=1"
	got := RedactURL(in)
	if strings.Contains(got, password) {
		t.Errorf("RedactURL leaked basic-auth password: %q", got)
	}
	if strings.Contains(got, "alice:") {
		t.Errorf("RedactURL should strip userinfo, got %q", got)
	}
	if !strings.Contains(got, "keep=1") {
		t.Errorf("RedactURL should preserve non-sensitive params, got %q", got)
	}
}

// TestRedactURL_NestedTokenInParamValue covers tokens nested inside a
// non-sensitive parameter value, both as a literal URL and percent-encoded.
func TestRedactURL_NestedTokenInParamValue(t *testing.T) {
	const secret = "nested-secret"
	cases := []struct {
		name string
		in   string
	}{
		{
			name: "literal nested url",
			in:   "https://host/cb?next=https://host/cb?token=" + secret,
		},
		{
			name: "percent-encoded nested url",
			in:   "https://host/cb?next=" + url.QueryEscape("https://host/cb?token="+secret),
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := RedactURL(tc.in)
			if strings.Contains(got, secret) {
				t.Errorf("RedactURL leaked nested token (%s): %q", tc.name, got)
			}
			if !strings.Contains(got, "REDACTED") {
				t.Errorf("RedactURL should redact nested token (%s): %q", tc.name, got)
			}
		})
	}
}
