package secrets

import (
	"regexp"
	"strings"
)

type credentialAssignmentStep struct {
	expression  *regexp.Regexp
	prefixGroup int
	// openValue marks expressions whose value pattern can begin with a quote
	// but stops at the first space or delimiter inside it.
	openValue bool
	// lineValue marks expressions whose unquoted value runs to the end of the
	// line. A quoted value still ends at its closing quote.
	lineValue bool
	// valueRun marks an expression that matches only the first byte of an
	// open value; the value runs on to the next openValueStop byte.
	valueRun bool
	// enclosed marks an expression whose first group may be a quote that
	// opens a string around the whole assignment ({"error":"X-Api-Key k"}).
	// The value then also ends at that string's unescaped closing quote.
	enclosed bool
	// accept, when set, rejects matches whose value does not have the shape of
	// a credential, so that rules without a key=value separator do not
	// redact ordinary prose. value[start:end] is the first word of the value.
	accept func(value string, start, end int) bool
}

var credentialAssignmentStepList = []credentialAssignmentStep{
	{expression: quotedSecretValue, prefixGroup: 1},
	{expression: singleQuotedSecretValue, prefixGroup: 1},
	{expression: quotedKeySchemeSecretValue, prefixGroup: 1},
	{expression: quotedKeyBareSecretValue, prefixGroup: 1},
	{expression: strongCredentialAssignment, prefixGroup: 2, openValue: true, lineValue: true, enclosed: true},
	{expression: separatorlessAuthorization, prefixGroup: 2, openValue: true, lineValue: true, enclosed: true, accept: looksLikeAuthorizationValue},
	{expression: separatorlessCookie, prefixGroup: 2, openValue: true, lineValue: true, enclosed: true, accept: firstWord(looksLikeCookieValue)},
	{expression: separatorlessAPIKey, prefixGroup: 2, openValue: true, valueRun: true, enclosed: true, accept: firstWord(looksLikeTokenValue)},
	{expression: schemeSecretAssignment, prefixGroup: 2},
	{expression: bareSecretEquals, prefixGroup: 2, openValue: true, valueRun: true},
	{expression: bareSecretColon, prefixGroup: 2, openValue: true, valueRun: true},
	{expression: bareBearerCredential, prefixGroup: 2, openValue: true, valueRun: true, enclosed: true, accept: firstWord(looksLikeTokenValue)},
}

func credentialAssignmentSteps() []credentialAssignmentStep {
	return credentialAssignmentStepList
}

// diagnosticCredentialWords are the words that follow "bearer" or "api key"
// in diagnostics rather than a credential ("bearer token missing", "api-key
// required"). Every other value fails closed, including short words, because
// a short alphabetic credential is still a credential.
var diagnosticCredentialWords = map[string]struct{}{
	"auth": {}, "authentication": {}, "authorization": {}, "credential": {},
	"credentials": {}, "error": {}, "expired": {}, "header": {}, "headers": {},
	"invalid": {}, "is": {}, "key": {}, "missing": {}, "not": {}, "prefix": {},
	"realm": {}, "redacted": {}, "required": {}, "scheme": {}, "token": {},
	"tokens": {}, "value": {}, "was": {},
}

// looksLikeTokenValue rejects the marker and the known diagnostic words above.
func looksLikeTokenValue(credential string) bool {
	credential = trimWordPunctuation(strings.TrimSpace(credential))
	if credential == "" {
		return false
	}
	end := credentialWordEnd(credential, 0, len(credential))
	if end != len(credential) {
		return true
	}
	_, diagnostic := diagnosticCredentialWords[strings.ToLower(credential)]
	return !diagnostic
}

func firstWord(accept func(string) bool) func(string, int, int) bool {
	return func(value string, start, end int) bool { return accept(value[start:end]) }
}

// looksLikeAuthorizationValue accepts a separator-less Authorization header
// whose first word, inside any opening quote, is a recognized scheme, is an
// opaque credential, or is a custom scheme word followed by another word on
// the same line ("Authorization Custom fake-secret"). Prose such as
// "authorization failed for lecture 42" starts with a diagnostic or function
// word instead of a scheme.
func looksLikeAuthorizationValue(value string, start, end int) bool {
	word := value[start:end]
	word = word[quoteOpenerWidth(word, 0):]
	if hasRecognizedCredentialScheme(word) {
		return true
	}
	if word == "" || isAuthorizationProseWord(word) {
		return false
	}
	// A credential with no scheme word ("Authorization eyJhbGci...") fails
	// closed.
	if looksLikeOpaqueCredential(word) {
		return true
	}
	if !isSchemeWord(word) {
		return false
	}
	next := end
	for next < len(value) && (value[next] == ' ' || value[next] == '\t') {
		next++
	}
	if next == end {
		return false
	}
	return trimWordPunctuation(value[next:credentialWordEnd(value, next, len(value))]) != ""
}

// authorizationProseWords start an "authorization ..." diagnostic rather than
// a custom scheme ("authorization failed request123").
var authorizationProseWords = map[string]struct{}{
	"a": {}, "an": {}, "and": {}, "are": {}, "as": {}, "at": {}, "be": {},
	"by": {}, "can": {}, "cannot": {}, "check": {}, "checks": {}, "could": {},
	"denied": {}, "did": {}, "does": {}, "errors": {}, "failed": {},
	"fails": {}, "failure": {}, "for": {}, "from": {}, "granted": {},
	"had": {}, "has": {}, "have": {}, "in": {}, "may": {}, "must": {},
	"needed": {}, "needs": {}, "of": {}, "ok": {}, "on": {}, "or": {},
	"passed": {}, "refused": {}, "rejected": {}, "should": {},
	"succeeded": {}, "the": {}, "to": {}, "via": {}, "will": {}, "with": {},
}

// trimWordPunctuation drops quotes and the sentence punctuation that prose
// puts around a word ("(token)", "denied.").
func trimWordPunctuation(word string) string {
	return strings.Trim(word, `"'\()[]<>.,:;!?`)
}

func isAuthorizationProseWord(word string) bool {
	word = strings.ToLower(trimWordPunctuation(word))
	_, prose := authorizationProseWords[word]
	_, diagnostic := diagnosticCredentialWords[word]
	return prose || diagnostic
}

func isSchemeWord(word string) bool {
	for index := 0; index < len(word); index++ {
		if !isCredentialKeyByte(word[index]) {
			return false
		}
	}
	return true
}

// minOpaqueCredentialBytes and maxPlainCredentialBytes describe a word that
// reads as a credential even with no scheme before it: long enough and
// carrying a digit or mixed case, or long enough that no ordinary word
// matches.
const (
	minOpaqueCredentialBytes = 8
	maxPlainCredentialBytes  = 20
)

func looksLikeOpaqueCredential(word string) bool {
	word = strings.Trim(word, `"'\`)
	if len(word) >= maxPlainCredentialBytes {
		return true
	}
	return len(word) >= minOpaqueCredentialBytes && (strings.ContainsAny(word, "0123456789") || hasInnerCapital(word))
}

// hasInnerCapital reports whether an ASCII capital letter follows a lowercase
// one, as in mixed-case tokens ("fakeABCdef") but not in "Lecture" or "HTTP".
func hasInnerCapital(word string) bool {
	for index := 1; index < len(word); index++ {
		if word[index] >= 'A' && word[index] <= 'Z' && word[index-1] >= 'a' && word[index-1] <= 'z' {
			return true
		}
	}
	return false
}

// looksLikeCookieValue accepts a separator-less cookie header only when its
// first word is a name=value pair or the value is quoted.
func looksLikeCookieValue(credential string) bool {
	credential = strings.TrimSpace(credential)
	if isQuotedValueStart(credential, 0) {
		return true
	}
	end := credentialWordEnd(credential, 0, len(credential))
	return strings.Contains(credential[:end], "=")
}

// credentialMatch is one assignment that a step recognized. value[start:end]
// is the credential that is replaced; opener and closer are the quote
// delimiters around a quoted value, which the replacement keeps.
type credentialMatch struct {
	matchStart int
	prefixEnd  int
	start      int
	end        int
	opener     string
	closer     string
	// resume is where the next search for the same step starts.
	resume   int
	accepted bool
	// boundaryQuote is the quote that ends a string enclosing the whole
	// assignment ({"error":"Cookie a=b"}), or zero.
	boundaryQuote byte
}

// nextCredentialMatch finds the next match of step in value at or after from.
// The plain replacement pass and the decoded-view range pass both use it, so
// they agree on where a quoted or nested value ends.
func nextCredentialMatch(value string, step credentialAssignmentStep, from int) (credentialMatch, bool) {
	index := step.expression.FindStringSubmatchIndex(value[from:])
	if index == nil {
		return credentialMatch{}, false
	}
	for position := range index {
		if index[position] >= 0 {
			index[position] += from
		}
	}
	prefixEnd, ok := credentialPrefixEnd(index, step.prefixGroup, len(value))
	if !ok {
		// Every step requires a non-empty value after its prefix; resume after
		// the match so the scan always advances.
		return credentialMatch{matchStart: index[0], prefixEnd: index[1], resume: max(index[1], from+1)}, true
	}
	// When the assignment itself sits inside a quoted string ({"error":
	// "Authorization Bearer ..."}), its value ends at that string's closing
	// quote, so the delimiters and the rest of the line stay intact.
	var boundaryQuote byte
	if step.enclosed && index[3]-index[2] == 1 && (value[index[2]] == '"' || value[index[2]] == '\'') {
		boundaryQuote = value[index[2]]
	}
	if step.accept != nil {
		wordEnd := index[1]
		if step.valueRun {
			wordEnd = step.valueEnd(value, prefixEnd, index[1], boundaryQuote)
		}
		if !step.accept(value, prefixEnd, wordEnd) {
			// A rejected separator-less rule keeps its value visible. Its
			// first word is checked only once, so resuming after that word
			// keeps the scan linear and still finds a later credential.
			return credentialMatch{matchStart: index[0], prefixEnd: prefixEnd, start: prefixEnd, end: wordEnd, resume: wordEnd}, true
		}
	}
	// A line value ends at a line break or the enclosing string's quote.
	if step.lineValue && quoteOpenerWidth(value, prefixEnd) == 0 {
		index[1] = lineValueEnd(value, prefixEnd, boundaryQuote)
	}
	match := credentialMatch{matchStart: index[0], prefixEnd: prefixEnd, start: prefixEnd, end: index[1], resume: index[1], boundaryQuote: boundaryQuote}
	if step.openValue {
		match = openCredentialValue(value, step, match)
	}
	match.accepted = match.end > match.start
	return match, true
}

// openCredentialValue sets where an open value ends. A value that is exactly
// one quoted string keeps its delimiters; any other value runs through a
// quote that a nested assignment leaves open.
func openCredentialValue(value string, step credentialAssignmentStep, match credentialMatch) credentialMatch {
	prefixEnd := match.prefixEnd
	width := quoteOpenerWidth(value, prefixEnd)
	if width == 0 {
		match.end = extendUnmatchedQuote(value, prefixEnd, step.valueEnd(value, prefixEnd, match.end, match.boundaryQuote))
		match.resume = match.end
		return match
	}
	closeStart, closeWidth := quotedValueClose(value, prefixEnd)
	closeEnd := closeStart + closeWidth
	if step.quotedValueStands(value, prefixEnd, closeStart, closeEnd, match.end) {
		// Replace only the contents and keep the delimiters, so later passes
		// see a quoted REDACTED marker instead of an open value that runs on
		// to the next break.
		match.start = prefixEnd + width
		match.end = closeStart
		match.opener = value[prefixEnd:match.start]
		match.closer = value[closeStart:closeEnd]
		match.resume = closeEnd
		return match
	}
	// Text that is not another assignment is glued to the closing quote
	// (password="a"b...), so the quotes may be part of the value. Keep the
	// whole match redacted, through any quote it leaves open; a line value
	// runs on to the end of its line.
	if step.lineValue {
		match.end = lineValueEnd(value, closeEnd, match.boundaryQuote)
	} else {
		match.end = extendUnmatchedQuote(value, prefixEnd, step.valueEnd(value, prefixEnd, match.end, match.boundaryQuote))
	}
	match.resume = match.end
	return match
}

// valueEnd returns where an open value that starts at start ends. matchEnd is
// the end of the expression's match, which is the whole value unless the
// expression matched only its first byte. Such a value also ends at an
// unescaped boundaryQuote when it is not zero.
func (step credentialAssignmentStep) valueEnd(value string, start, matchEnd int, boundaryQuote byte) int {
	if !step.valueRun {
		return matchEnd
	}
	end := start
	for end < len(value) && !openValueStop(value[end]) {
		if boundaryQuote != 0 && value[end] == boundaryQuote && !isEscapedByte(value, end) {
			break
		}
		end++
	}
	return end
}

// quotedValueStands reports whether a quoted value that closes at closeEnd is
// the whole value: the open value ends at or before its closing quote, or
// another assignment is glued to that quote. For a valueRun step it looks no
// further than the key after the quote, so the scan stays linear.
func (step credentialAssignmentStep) quotedValueStands(value string, start, closeStart, closeEnd, matchEnd int) bool {
	switch {
	case step.lineValue:
		return lineQuotedValueStands(value, closeStart, closeEnd)
	case !step.valueRun:
		return closeEnd >= matchEnd || startsAssignment(value[closeEnd:matchEnd])
	case closeEnd >= len(value) || openValueStop(value[closeEnd]) || containsOpenValueStop(value[start:closeEnd]):
		return true
	}
	keyEnd := closeEnd
	for keyEnd < len(value) && isCredentialKeyByte(value[keyEnd]) {
		keyEnd++
	}
	return keyEnd > closeEnd && keyEnd < len(value) && (value[keyEnd] == '=' || value[keyEnd] == ':')
}

// lineQuotedValueStands reports whether a quoted line value is the whole
// value: its quote is unterminated or ends an enclosing string, or a
// delimiter, another quote or another assignment follows its closing quote.
// Other glued text may be part of the value, so the value then runs on to the
// end of the line.
func lineQuotedValueStands(value string, closeStart, closeEnd int) bool {
	return closeEnd == closeStart || closeEnd >= len(value) || openValueStop(value[closeEnd]) ||
		strings.IndexByte(`"'\`, value[closeEnd]) >= 0 || startsAssignment(value[closeEnd:])
}

func containsOpenValueStop(text string) bool {
	for index := 0; index < len(text); index++ {
		if openValueStop(text[index]) {
			return true
		}
	}
	return false
}

// openValueStop reports whether character ends a bare value, matching the
// [^\s,;&}] class of the bare assignment expressions.
func openValueStop(character byte) bool {
	switch character {
	case '\t', '\n', '\f', '\r', ' ', ',', ';', '&', '}':
		return true
	}
	return false
}

// lineValueEnd finds the end of a value that runs to the end of its line,
// stopping at a line break, a query separator like the strong assignment
// expression, or an unescaped boundaryQuote when it is not zero.
func lineValueEnd(value string, end int, boundaryQuote byte) int {
	for end < len(value) && value[end] != '\r' && value[end] != '\n' && value[end] != '&' {
		if boundaryQuote != 0 && value[end] == boundaryQuote && !isEscapedByte(value, end) {
			break
		}
		end++
	}
	return end
}

// startsAssignment reports whether text begins with a key followed by '=' or
// ':', as when a second assignment is glued to a closing quote.
func startsAssignment(text string) bool {
	index := 0
	for index < len(text) && isCredentialKeyByte(text[index]) {
		index++
	}
	if index == 0 {
		return false
	}
	for index < len(text) && (text[index] == ' ' || text[index] == '\t') {
		index++
	}
	return index < len(text) && (text[index] == '=' || text[index] == ':')
}

func isCredentialKeyByte(character byte) bool {
	lower := character | 0x20
	return lower >= 'a' && lower <= 'z' || character >= '0' && character <= '9' || character == '_' || character == '-' || character == '.'
}

// extendUnmatchedQuote extends an open value that ends inside a quote opened
// by a nested assignment (password=abc"sig="x y") through that quote's
// closing partner. Only a quote right after '=' or ':', possibly escaped
// (sig=\"x y\"), counts as an opener, so apostrophes in prose ("don't") do
// not extend the value.
func extendUnmatchedQuote(value string, start, end int) int {
	for index := start; index < end; index++ {
		character := value[index]
		if character != '"' && character != '\'' {
			continue
		}
		opener := index
		for opener > start && index-opener <= maxQuoteEscapeDepth && value[opener-1] == '\\' {
			opener--
		}
		if opener <= start || (value[opener-1] != '=' && value[opener-1] != ':') || quoteOpenerWidth(value, opener) == 0 {
			continue
		}
		closeStart, closeWidth := quotedValueClose(value, opener)
		if closeEnd := closeStart + closeWidth; closeEnd >= end {
			return max(end, closeEnd)
		} else if closeEnd > index {
			index = closeEnd - 1
		}
	}
	return end
}

func replaceCredentialValues(value string, step credentialAssignmentStep) (string, RedactionEvidence) {
	var evidence RedactionEvidence
	var scrubbed strings.Builder
	last := 0
	// Search again from where each match says to resume rather than from the
	// end of each match. A quoted value is replaced through its closing quote,
	// so a key inside it is never seen, and a key right after that quote is
	// found with the start of the remaining text standing in for the quote as
	// its boundary. Any other match ends before a byte that cannot start a key,
	// so resuming there finds the same matches as one search over the whole
	// text.
	for last < len(value) {
		match, ok := nextCredentialMatch(value, step, last)
		if !ok {
			break
		}
		if !match.accepted {
			scrubbed.WriteString(value[last:match.resume])
			last = match.resume
			continue
		}
		scrubbed.WriteString(value[last:match.prefixEnd])
		scrubbed.WriteString(match.opener)
		scrubbed.WriteString("REDACTED")
		scrubbed.WriteString(match.closer)
		switch credential := value[match.start:match.end]; {
		case credential != "REDACTED":
			evidence.values = append(evidence.values, credential)
		case match.opener != "":
			// A quoted marker is still a recognized assignment. Count it, as
			// callers compare counts across views, but record no value: the
			// marker itself stays visible in the output by design.
			evidence.values = append(evidence.values, "")
		}
		last = match.resume
	}
	scrubbed.WriteString(value[last:])
	return scrubbed.String(), evidence
}
