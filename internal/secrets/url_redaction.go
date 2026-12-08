package secrets

import (
	"net/url"
	"strings"
)

func scrubRawQueryWithEvidence(s string) (string, RedactionEvidence) {
	var evidence RedactionEvidence
	indices := sensitiveQueryRe.FindAllStringSubmatchIndex(s, -1)
	if len(indices) == 0 {
		return s, evidence
	}
	var scrubbed strings.Builder
	last := 0
	for _, index := range indices {
		scrubbed.WriteString(s[last:index[0]])
		scrubbed.Write(sensitiveQueryRe.ExpandString(nil, "${1}${2}=REDACTED", s, index))
		match := s[index[0]:index[1]]
		separator := strings.IndexByte(match, '=')
		separatorWidth := 1
		if separator < 0 {
			separator = strings.Index(strings.ToLower(match), "%3d")
			separatorWidth = len("%3d")
		}
		if separator >= 0 {
			value := match[separator+separatorWidth:]
			if value != "REDACTED" {
				evidence.values = append(evidence.values, value)
			}
		}
		last = index[1]
	}
	scrubbed.WriteString(s[last:])
	return scrubbed.String(), evidence
}

func scrubRawWithEvidence(rawURL string) (string, RedactionEvidence) {
	return scrubRawWithEvidenceDepth(rawURL, 0)
}

const maxRawPercentDecodeDepth = 3

func scrubRawWithEvidenceDepth(rawURL string, depth int) (string, RedactionEvidence) {
	var evidence RedactionEvidence
	withoutUserinfo, userinfoEvidence := stripRawUserinfo(rawURL)
	evidence.values = append(evidence.values, userinfoEvidence.values...)
	scrubbed, queryEvidence := scrubRawQueryWithEvidence(withoutUserinfo)
	evidence.values = append(evidence.values, queryEvidence.values...)
	// A decoded non-sensitive query value can still contain a bare assignment
	// such as token=SECRET. Apply the same bounded assignment scrubber used by
	// free-form diagnostics before returning a raw URL view.
	if assigned, assignmentEvidence := scrubEncodedAssignmentsWithEvidence(scrubbed); assigned != scrubbed {
		scrubbed = assigned
		evidence.values = append(evidence.values, assignmentEvidence.values...)
	}
	if depth >= maxRawPercentDecodeDepth {
		if _, stillEncoded := decodePercentEscapes(scrubbed); stillEncoded {
			// A credential may still be hidden behind another percent-encoded
			// layer. Do not return a partially decoded representation after the
			// bounded work budget is exhausted.
			return "REDACTED", evidence
		}
		return scrubbed, evidence
	}
	decoded, changed := decodePercentEscapes(scrubbed)
	if !changed {
		return scrubbed, evidence
	}
	if embedded, embeddedEvidence := scrubEmbeddedURLsWithEvidence(decoded, depth); embedded != decoded {
		evidence.values = append(evidence.values, embeddedEvidence.values...)
		return embedded, evidence
	}
	decodedScrubbed, decodedEvidence := scrubRawWithEvidenceDepth(decoded, depth+1)
	if decodedScrubbed == decoded {
		return scrubbed, evidence
	}
	evidence.values = append(evidence.values, decodedEvidence.values...)
	return decodedScrubbed, evidence
}

func scrubEmbeddedURLsWithEvidence(value string, depth int) (string, RedactionEvidence) {
	if depth >= maxURLRedactionDepth {
		return value, RedactionEvidence{}
	}
	indices := httpsSchemeRe.FindAllStringIndex(value, -1)
	if len(indices) == 0 {
		return value, RedactionEvidence{}
	}
	if len(indices) > maxEmbeddedURLCandidates {
		// A diagnostic with an unbounded number of nested URL candidates is not a
		// useful presentation. Do not leave candidates after a fixed work budget
		// where one of them could still carry a credential.
		return "REDACTED", RedactionEvidence{}
	}
	// When the decoded value is itself one complete URL, handing it back to
	// redactURLWithEvidenceDepth would recurse on the same candidate. Let the
	// raw decoder advance its depth in that case; genuinely embedded or
	// multiple URL candidates are still processed below.
	if len(indices) == 1 && indices[0][0] == 0 && indices[0][1] == len(value) {
		return value, RedactionEvidence{}
	}
	var evidence RedactionEvidence
	changed := false
	for occurrence := len(indices) - 1; occurrence >= 0; occurrence-- {
		start := indices[occurrence][0]
		end := start
		for end < len(value) {
			switch value[end] {
			case ' ', '\t', '\r', '\n', '"', '\'', '<', '>':
				goto embeddedURLDone
			default:
				end++
			}
		}
	embeddedURLDone:
		if len(indices) == 1 && start == 0 && end == len(value) {
			continue
		}
		redacted, redactedChanged, urlEvidence := redactURLWithEvidenceDepth(value[start:end], depth+1)
		if redactedChanged {
			value = value[:start] + redacted + value[end:]
			changed = true
		}
		evidence.values = append(evidence.values, urlEvidence.values...)
	}
	if !changed {
		return value, evidence
	}
	return value, evidence
}

func stripRawUserinfo(rawURL string) (string, RedactionEvidence) {
	var evidence RedactionEvidence
	indices := httpsSchemeRe.FindAllStringIndex(rawURL, -1)
	if len(indices) == 0 {
		return rawURL, evidence
	}
	var scrubbed strings.Builder
	last := 0
	changed := false
	for _, index := range indices {
		authorityStart := index[1]
		authorityEnd := authorityStart
		for authorityEnd < len(rawURL) {
			switch rawURL[authorityEnd] {
			case '/', '?', '#', ' ', '\t', '\r', '\n', '"', '\'', '<', '>':
				goto authorityDone
			default:
				authorityEnd++
			}
		}
	authorityDone:
		authority := rawURL[authorityStart:authorityEnd]
		at := strings.LastIndexByte(authority, '@')
		if at < 0 {
			continue
		}
		if !changed {
			scrubbed.Grow(len(rawURL))
		}
		scrubbed.WriteString(rawURL[last:index[0]])
		scrubbed.WriteString(rawURL[index[0]:index[1]])
		credential := authority[:at]
		if credential != "" && credential != "REDACTED" {
			evidence.values = append(evidence.values, credential)
		}
		scrubbed.WriteString(authority[at+1:])
		last = authorityEnd
		changed = true
	}
	if !changed {
		return rawURL, evidence
	}
	scrubbed.WriteString(rawURL[last:])
	return scrubbed.String(), evidence
}

func decodePercentEscapes(value string) (string, bool) {
	var decoded strings.Builder
	changed := false
	for index := 0; index < len(value); index++ {
		if value[index] != '%' || index+2 >= len(value) {
			decoded.WriteByte(value[index])
			continue
		}
		high, highOK := percentNibble(value[index+1])
		low, lowOK := percentNibble(value[index+2])
		if !highOK || !lowOK {
			decoded.WriteByte(value[index])
			continue
		}
		decoded.WriteByte(high<<4 | low)
		index += 2
		changed = true
	}
	if !changed {
		return value, false
	}
	return decoded.String(), true
}

func percentNibble(value byte) (byte, bool) {
	switch {
	case value >= '0' && value <= '9':
		return value - '0', true
	case value >= 'a' && value <= 'f':
		return value - 'a' + 10, true
	case value >= 'A' && value <= 'F':
		return value - 'A' + 10, true
	default:
		return 0, false
	}
}

// ScrubURLs redacts credentials from absolute HTTP URLs embedded in text
// without applying the free-form assignment rules.
func ScrubURLs(s string) string {
	return ScrubCredentialURLs(s)
}

// ScrubCredentialURLs redacts only URL candidates that actually contain
// credentials. Candidates without credentials are returned byte-for-byte so a
// caller can use an internal separator marker without re-encoding prose.
func ScrubCredentialURLs(s string) string {
	scrubbed, _ := ScrubCredentialURLsWithEvidence(s)
	return scrubbed
}

// ScrubCredentialURLsWithEvidence applies ScrubCredentialURLs and returns
// opaque evidence for every credential value it recognized. The evidence is
// intended only for in-process comparison between differently decoded views.
func ScrubCredentialURLsWithEvidence(s string) (string, RedactionEvidence) {
	if len(s) > maxScrubInputSize {
		return "REDACTED", RedactionEvidence{}
	}
	return scrubCredentialURLsWithEvidenceDepth(s, 0)
}

func scrubCredentialURLsWithEvidenceDepth(s string, depth int) (string, RedactionEvidence) {
	if s == "" {
		return s, RedactionEvidence{}
	}
	var evidence RedactionEvidence
	indices := urlTokenRe.FindAllStringIndex(s, -1)
	if len(indices) == 0 {
		return s, evidence
	}
	var scrubbed strings.Builder
	last := 0
	for _, index := range indices {
		scrubbed.WriteString(s[last:index[0]])
		rawURL := s[index[0]:index[1]]
		redacted, changed, urlEvidence := redactURLWithEvidenceDepth(rawURL, depth)
		if changed {
			scrubbed.WriteString(redacted)
		} else {
			scrubbed.WriteString(rawURL)
		}
		evidence.values = append(evidence.values, urlEvidence.values...)
		last = index[1]
	}
	scrubbed.WriteString(s[last:])
	return scrubbed.String(), evidence
}

// RedactURL returns rawURL with sensitive data scrubbed: embedded HTTP
// userinfo is removed, and sensitive query or fragment parameters are replaced
// with "REDACTED". Tokens nested inside the value of a non-sensitive parameter
// (e.g. ?next=...?token=SECRET, including percent-encoded forms) are scrubbed
// too, since values are decoded before inspection. If rawURL cannot be parsed,
// the raw string is scrubbed directly.
func RedactURL(rawURL string) string {
	if len(rawURL) > maxScrubInputSize {
		return "REDACTED"
	}
	redacted, _, _ := redactURLWithEvidence(rawURL)
	return redacted
}

// RedactURLWithToken redacts URL credentials and the caller-provided token,
// even when the token appears under an unknown query key. It never returns a
// token-bearing representation to the caller.
func RedactURLWithToken(rawURL, token string) string {
	return replaceTokenVariants(RedactURL(rawURL), token)
}

func redactURLWithEvidence(rawURL string) (string, bool, RedactionEvidence) {
	return redactURLWithEvidenceDepth(rawURL, 0)
}

const (
	maxURLRedactionDepth     = 16
	maxFragmentRedactionSize = 64 * 1024
	maxEmbeddedURLCandidates = 64
)

func redactURLWithEvidenceDepth(rawURL string, depth int) (string, bool, RedactionEvidence) {
	var evidence RedactionEvidence
	if rawURL == "" {
		return rawURL, false, evidence
	}
	u, err := url.Parse(rawURL)
	if err != nil {
		redacted, rawEvidence := scrubRawWithEvidence(rawURL)
		return redacted, redacted != rawURL, rawEvidence
	}
	changed := u.User != nil
	if u.User != nil {
		evidence.values = append(evidence.values, u.User.String())
	}
	u.User = nil // strip embedded HTTP basic-auth credentials
	if u.Fragment != "" {
		fragment, fragmentEvidence := scrubFragmentWithEvidenceDepth(u.Fragment, depth+1)
		if fragment != u.Fragment {
			u.Fragment = fragment
			// RawFragment is an optional spelling of Fragment. Clear it after
			// changing the decoded value so URL.String cannot restore the leak.
			u.RawFragment = ""
			changed = true
		}
		evidence.values = append(evidence.values, fragmentEvidence.values...)
	}
	// ParseQuery treats an encoded '=' as part of the key (for example,
	// token%3Dsecret), and silently leaves double-encoded delimiters behind.
	// Scrub the raw spelling first; the bounded decoder in scrubRawWithEvidence
	// also catches mixed encodings such as a%62ccess_token.
	rawQuery, rawQueryEvidence := scrubRawWithEvidence("?" + u.RawQuery)
	if rawQuery != "?"+u.RawQuery {
		u.RawQuery = strings.TrimPrefix(rawQuery, "?")
		changed = true
	}
	evidence.values = append(evidence.values, rawQueryEvidence.values...)
	// Scrub sensitive keys, and scrub any sensitive URL embedded in the decoded
	// value of a non-sensitive parameter (covers percent-encoded nested tokens).
	params, queryErr := url.ParseQuery(u.RawQuery)
	if queryErr != nil {
		// url.Parse accepts some malformed raw queries and URL.Query silently
		// drops their values. Fall back to delimiter-preserving scrubbing so a
		// malformed escape cannot either leak a credential or erase diagnostics.
		redacted, rawEvidence := scrubRawWithEvidence(rawURL)
		return redacted, redacted != rawURL, evidence.Combined(rawEvidence)
	}
	for key, vals := range params {
		if isSensitiveParam(key) {
			for _, value := range vals {
				if value != "REDACTED" {
					changed = true
					evidence.values = append(evidence.values, value)
				}
			}
			params[key] = []string{"REDACTED"}
			continue
		}
		for i, v := range vals {
			scrubInput := v
			prefix := ""
			if !strings.ContainsAny(scrubInput, "?&;#") {
				prefix = "?"
				scrubInput = prefix + scrubInput
			}
			if scrubbed, nestedEvidence := scrubRawWithEvidence(scrubInput); scrubbed != scrubInput {
				vals[i] = strings.TrimPrefix(scrubbed, prefix)
				changed = true
				evidence.values = append(evidence.values, nestedEvidence.values...)
			}
		}
	}
	u.RawQuery = params.Encode()
	return u.String(), changed, evidence
}

func scrubFragmentWithEvidenceDepth(fragment string, depth int) (string, RedactionEvidence) {
	if len(fragment) > maxFragmentRedactionSize || depth >= maxURLRedactionDepth {
		// Once the bounded work budget is exhausted, preserve no fragment text:
		// an unknown nested parameter may contain a credential that cannot be
		// enumerated safely without unbounded recursion or allocation.
		return "REDACTED", RedactionEvidence{}
	}
	candidate := fragment
	for decodeDepth := 0; decodeDepth <= 2; decodeDepth++ {
		// Treat query-shaped fragments as parameter lists so an &-delimited
		// safe field is retained when a preceding credential is removed.
		scrubbed, evidence := scrubRawWithEvidence("#" + candidate)
		if scrubbed != "#"+candidate {
			return strings.TrimPrefix(scrubbed, "#"), evidence
		}
		scrubbed, evidence = scrubWithEvidenceDepth(candidate, depth)
		if scrubbed != candidate {
			return scrubbed, evidence
		}
		next, err := url.QueryUnescape(candidate)
		if err != nil || next == candidate {
			break
		}
		candidate = next
	}
	return fragment, RedactionEvidence{}
}
