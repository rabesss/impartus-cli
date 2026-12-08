// Package secrets provides redaction helpers that keep sensitive data
// (notably auth tokens embedded in upstream URLs) out of logs and errors.
//
// It has no internal dependencies, so it can be imported by both
// internal/client and internal/downloader without creating an import cycle.
package secrets

import (
	"net/url"
	"regexp"
	"sort"
	"strings"
	"unicode"
	"unicode/utf8"
)

// sensitiveParams is the single source of truth for URL parameter keys whose
// values may carry credentials or signed tokens. Values are replaced with
// "REDACTED" before logging. The malformed-URL fallback regex is derived from
// these keys (see sensitiveQueryRe) so the two redaction paths cannot drift.
var sensitiveParams = map[string]bool{
	"access_token":        true,
	"token":               true,
	"sig":                 true,
	"signature":           true,
	"secret":              true,
	"key":                 true,
	"api_key":             true,
	"auth":                true,
	"authorization":       true,
	"cookie":              true,
	"cookie2":             true,
	"set-cookie":          true,
	"set-cookie2":         true,
	"set_cookie2":         true,
	"setcookie2":          true,
	"x-api-key":           true,
	"x_api_key":           true,
	"api-key":             true,
	"apikey":              true,
	"xapikey":             true,
	"proxy-authorization": true,
	"proxy_authorization": true,
	"proxyauthorization":  true,
	"set_cookie":          true,
	"setcookie":           true,
	"access-token":        true,
	"accesstoken":         true,
	"refresh_token":       true,
	"refresh-token":       true,
	"refreshtoken":        true,
	"client_secret":       true,
	"client-secret":       true,
	"clientsecret":        true,
	"password":            true,
}

// urlTokenRe matches absolute http(s) URLs embedded in free-form text so they
// can be scrubbed even when an error string was built without a structured URL.
var urlTokenRe = regexp.MustCompile(`(?i)https?://[^\s"'<>]+`)

// sensitiveQueryRe matches sensitive query or fragment parameters (key=value)
// at a URL delimiter boundary. It is built from sensitiveParams so there is
// one source of truth, and tolerates malformed URLs that url.Parse refuses.
var sensitiveQueryRe = buildSensitiveQueryRe()

// httpsSchemeRe finds URL authorities in raw diagnostic text. Userinfo is
// stripped with stripRawUserinfo rather than a single regexp match so
// repeated "@" delimiters cannot leave an earlier credential-bearing prefix.
var httpsSchemeRe = regexp.MustCompile(`(?i)https?://`)

// Free-form response bodies use the same exact credential keys as URL query
// redaction, plus common suffix forms such as refresh_token and client_secret.
// Building the regex from sensitiveParams keeps sig/signature and future keys
// from drifting between URL and body sanitization.
var sensitiveAssignmentKey = buildSensitiveAssignmentKey()

// credentialKeySuffix lists the compound *_key names that carry credentials.
// It is explicit so that unrelated names such as cache_key or sort_key are not
// redacted.
const credentialKeySuffix = `[a-z0-9_-]*(?:api|private|secret|access|signing|encryption)[_-]?key` // #nosec G101 -- a key-name pattern, not a credential

var credentialSchemes = []string{"bearer", "basic", "token", "apikey", "oauth"}
var quotedSecretValue = regexp.MustCompile(
	`(?i)(\b` + sensitiveAssignmentKey + `\s*["']\s*[:=]\s*")((?:\\.|[^"\\])*)`,
)
var singleQuotedSecretValue = regexp.MustCompile(
	`(?i)(\b` + sensitiveAssignmentKey + `\s*["']\s*[:=]\s*')((?:\\.|[^'\\])*)`,
)
var quotedKeySchemeSecretValue = regexp.MustCompile(
	`(?i)(\b` + sensitiveAssignmentKey + `\s*["']\s*[:=]\s*)(?:` + strings.Join(credentialSchemes, "|") + `)\s+[^\s,;&}]+`,
)
var quotedKeyBareSecretValue = regexp.MustCompile(
	`(?i)(\b` + sensitiveAssignmentKey + `\s*["']\s*[:=]\s*)[^\s"',;&}][^\s,;&}]*`,
)

// strongCredentialAssignment matches only the first byte of the value; the
// shared matcher finds where the value ends (its closing quote or the end of
// the line). Matching through the end of the line here would rescan the rest
// of the line for every short quoted header on it.
var strongCredentialAssignment = regexp.MustCompile(
	`(?i)(^|[^/\\a-z0-9_-])((?:authorization|proxy[-_]?authorization|auth|(?:x[-_])?api[-_]?key|cookie2?|set[-_]?cookie2?)\s*[:=]\s*)[^\r\n&]`,
)

// Header dumps sometimes separate the name from the value with whitespace
// only ("Authorization Bearer ...", "Cookie a=b"). These forms are accepted at
// the start of the text or after whitespace or a structural delimiter, and only when the
// first word of the value has the shape of a credential (see the step's
// accept function), so prose such as "authorization failed" or "cookie
// consent" stays readable. The expressions match only that first word; an
// accepted Authorization or Cookie value is then extended to the end of the
// line, so a rejected one never costs a scan of the rest of the line.
const separatorlessBoundary = `(?i)(^|[\s,;:=(\[{"'])`

var separatorlessAuthorization = regexp.MustCompile(
	separatorlessBoundary + `(\s*(?:proxy[-_]?)?authorization[ \t]+)[^\s&]+`,
)
var separatorlessCookie = regexp.MustCompile(
	separatorlessBoundary + `(\s*(?:set[-_]?)?cookie2?[ \t]+)[^\s&]+`,
)
var separatorlessAPIKey = regexp.MustCompile(
	separatorlessBoundary + `(\s*(?:x[-_])?api[-_]?key[ \t]+)[^\s,;&}]`,
)

// bareBearerCredential redacts the credential after a standalone "Bearer"
// scheme word that has no key in front of it. Like the separator-less api key
// it matches only the first byte; the value runs on through any quote or
// backslash inside it to the next delimiter.
var bareBearerCredential = regexp.MustCompile(
	`(?i)(^|[^a-z0-9_-])(bearer[ \t]+)[^\s,;&}]`,
)
var schemeSecretAssignment = regexp.MustCompile(
	`(?i)(^|[^/\\a-z0-9_-])(` + sensitiveAssignmentKey + `\s*[:=]\s*)(?:` + strings.Join(credentialSchemes, "|") + `)\s+[^\s,;&}]+`,
)

// bareSecretEquals and bareSecretColon match only the first byte of the
// value. The value runs on to the next byte that openValueStop accepts, and
// the shared matcher finds that end only when it needs it: a quoted value
// resumes at its closing quote, so matching the whole run here would rescan
// the rest of a line of glued quoted assignments for each one.
var bareSecretEquals = regexp.MustCompile(
	`(?i)(^|[^/\\a-z0-9_-])(` + sensitiveAssignmentKey + `\s*=\s*)[^\s,;&}]`,
)
var bareSecretColon = regexp.MustCompile(
	`(?i)(^|[^/\\a-z0-9_-])(` + sensitiveAssignmentKey + `\s*:\s*)[^\s,;&}]`,
)

// RedactionEvidence records credential values recognized during a scrub. The
// values remain private so callers can compare detection views without making
// sensitive text available for logging or presentation.
type RedactionEvidence struct {
	values []string
}

// Count returns the number of credential values recognized during a scrub.
func (evidence RedactionEvidence) Count() int {
	return len(evidence.values)
}

// Combined returns the evidence from both scrub passes without exposing the
// credential values they contain.
func (evidence RedactionEvidence) Combined(other RedactionEvidence) RedactionEvidence {
	combined := RedactionEvidence{values: make([]string, 0, len(evidence.values)+len(other.values))}
	combined.values = append(combined.values, evidence.values...)
	combined.values = append(combined.values, other.values...)
	return combined
}

// HasVisibleValueIn reports whether any recognized credential value remains in
// candidate after both are transformed into the caller's presentation view.
// The values stay private: callers can ask the security question without
// receiving credential material that could accidentally be logged.
func (evidence RedactionEvidence) HasVisibleValueIn(candidate string, normalize func(string) string) bool {
	visible := normalize(candidate)
	for _, value := range evidence.values {
		credential := normalize(value)
		// A view can see the marker through extra bytes (for example a
		// colored "REDACTED"); once normalized it is the marker, not a value.
		if credential != "" && credential != "REDACTED" && containsVisibleCredential(visible, credential) {
			return true
		}
	}
	return false
}

func containsVisibleCredential(visible, credential string) bool {
	// Short values commonly occur inside unrelated words or status numbers.
	// Their real scrub sites are delimiter-bounded assignments or URL fields,
	// so require the same token boundaries when checking the sanitized output.
	if utf8.RuneCountInString(credential) > 2 {
		return strings.Contains(visible, credential)
	}
	for searchFrom := 0; searchFrom <= len(visible)-len(credential); {
		index := strings.Index(visible[searchFrom:], credential)
		if index < 0 {
			return false
		}
		index += searchFrom
		end := index + len(credential)
		beforeBoundary := index == 0
		if !beforeBoundary {
			character, _ := utf8.DecodeLastRuneInString(visible[:index])
			beforeBoundary = !unicode.IsLetter(character) && !unicode.IsNumber(character)
		}
		afterBoundary := end == len(visible)
		if !afterBoundary {
			character, _ := utf8.DecodeRuneInString(visible[end:])
			afterBoundary = !unicode.IsLetter(character) && !unicode.IsNumber(character)
		}
		if beforeBoundary && afterBoundary {
			return true
		}
		searchFrom = end
	}
	return false
}

func buildSensitiveQueryRe() *regexp.Regexp {
	keys := make([]string, 0, len(sensitiveParams))
	for k := range sensitiveParams {
		keys = append(keys, encodedQueryKeyPattern(k))
	}
	sort.Strings(keys)
	return regexp.MustCompile(`(?i)([?&;#])(` + strings.Join(keys, "|") + `)(?:=|%3d)[^&#;\s]*`)
}

// encodedQueryKeyPattern matches a credential key whether its bytes are
// written literally or percent-encoded. URL parsing handles this distinction
// for well-formed URLs; the raw fallback uses this pattern when an unrelated
// component (for example, a malformed path escape) prevents parsing.
func encodedQueryKeyPattern(key string) string {
	var pattern strings.Builder
	pattern.WriteString("(?:")
	for i := 0; i < len(key); i++ {
		pattern.WriteString("(?:")
		pattern.WriteString(regexp.QuoteMeta(string(key[i])))
		pattern.WriteString("|%")
		const hex = "0123456789ABCDEF"
		pattern.WriteByte(hex[key[i]>>4])
		pattern.WriteByte(hex[key[i]&0x0f])
		pattern.WriteString(")")
	}
	pattern.WriteString(")")
	return pattern.String()
}

func buildSensitiveAssignmentKey() string {
	keys := make([]string, 0, len(sensitiveParams)+5)
	for key := range sensitiveParams {
		keys = append(keys, regexp.QuoteMeta(key))
	}
	keys = append(keys, "authorization", "password", "cookie2?", `set[-_]?cookie2?`, `(?:x[_-])?api[_-]?key`, `[a-z0-9_-]+(?:token|password|secret|signature)`, credentialKeySuffix)
	sort.Strings(keys)
	return `(?:` + strings.Join(keys, "|") + `)`
}

func isSensitiveParam(key string) bool {
	if len(key) > maxCredentialKeyRunes*utf8.UTFMax {
		// A key this large cannot be a normal bounded alias. Treat it as
		// sensitive so callers that use this predicate for request policy do not
		// forward a credential hidden in an attacker-sized encoding.
		return true
	}
	for depth := 0; depth <= maxSensitiveParamDecodeDepth; depth++ {
		if isCanonicalSensitiveParamKey(key) {
			return true
		}
		decoded, err := url.QueryUnescape(key)
		if err != nil || decoded == key {
			return false
		}
		key = decoded
	}
	// A still-changing key has exceeded the bounded canonicalization budget.
	// Keep request policy fail-closed rather than forwarding a value whose
	// sensitive alias is hidden behind more decoding layers.
	return true
}

const maxSensitiveParamDecodeDepth = maxCredentialDecodeDepth*2 + 2

// isCanonicalSensitiveParamKey applies the same bounded JSON decoding and
// Unicode format-character removal used by free-form assignment scrubbing.
// URL query keys are attacker-controlled, so do not allocate decoded views for
// keys larger than the assignment-key budget.
func isCanonicalSensitiveParamKey(key string) bool {
	if len(key) > maxCredentialKeyRunes*utf8.UTFMax {
		return false
	}
	for depth := 0; depth <= maxCredentialDecodeDepth; depth++ {
		canonical := canonicalCredentialKey(key)
		if sensitiveParams[canonical] || sensitiveParams[strings.ReplaceAll(canonical, "-", "_")] {
			return true
		}
		if !strings.Contains(key, `\`) {
			return false
		}
		view := decodeEncodedViewLayer(rawEncodedView(key), false)
		if !view.changed || len(view.text) > maxCredentialKeyRunes*utf8.UTFMax {
			return false
		}
		key = view.text
	}
	return false
}

// IsCredentialScheme reports whether value is an authentication scheme that
// gives the following word credential semantics in free-form diagnostics.
func IsCredentialScheme(value string) bool {
	for _, scheme := range credentialSchemes {
		if strings.EqualFold(value, scheme) {
			return true
		}
	}
	return false
}

// IsSensitiveQueryKey reports whether key is one of the credential-bearing
// query aliases covered by URL redaction. It is shared with request policy
// code so stripping and diagnostics cannot drift as aliases are added.
func IsSensitiveQueryKey(key string) bool {
	return isSensitiveParam(key)
}

// Scrub redacts sensitive URLs and credential assignments from free-form text.
// It is the shared defense-in-depth boundary for logs, terminal output, and
// durable error summaries.
func Scrub(s string) string {
	scrubbed, _ := ScrubWithEvidence(s)
	return scrubbed
}

// ScrubWithEvidence applies Scrub and returns opaque evidence for every
// credential value it recognized. Callers must use the evidence only for
// in-process comparison and must never persist or present it.
func ScrubWithEvidence(s string) (string, RedactionEvidence) {
	// Diagnostics are untrusted input. Refuse oversized values before URL
	// matching, regular-expression passes, or span allocation can turn them
	// into attacker-controlled work. Callers still get a fixed safe marker.
	if len(s) > maxScrubInputSize {
		return "REDACTED", RedactionEvidence{}
	}
	return scrubWithEvidenceDepth(s, 0)
}

func scrubWithEvidenceDepth(s string, depth int) (string, RedactionEvidence) {
	if s == "" {
		return s, RedactionEvidence{}
	}
	scrubbed, evidence := scrubCredentialURLsWithEvidenceDepth(s, depth)
	for _, step := range credentialAssignmentSteps() {
		var stepEvidence RedactionEvidence
		scrubbed, stepEvidence = replaceCredentialValues(scrubbed, step)
		evidence.values = append(evidence.values, stepEvidence.values...)
	}
	encoded, encodedEvidence := scrubEncodedAssignmentsWithEvidence(scrubbed)
	if encoded != scrubbed {
		scrubbed = encoded
	}
	evidence.values = append(evidence.values, encodedEvidence.values...)
	return scrubbed, evidence
}

// credentialAssignmentStep is one free-form credential rule. The text of the
// match up to the end of capture group prefixGroup is kept; the rest of the
// match is the credential value that is replaced.

// ScrubError returns the error's message with embedded credentials scrubbed.
// It returns "" for a nil error.
func ScrubError(err error) string {
	if err == nil {
		return ""
	}
	return Scrub(safeErrorMessage(err))
}
