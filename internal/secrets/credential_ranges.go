package secrets

import (
	"regexp"
	"slices"
	"sort"
	"strings"
	"unicode"
	"unicode/utf8"
)

const (
	maxScrubInputSize        = 64 * 1024
	maxCredentialDecodeDepth = 3
	maxCredentialKeyRunes    = 128
)

type credentialValueRange struct {
	start int
	end   int
}

// scrubEncodedAssignmentsWithEvidence applies the free-form assignment rules
// to a bounded sequence of decoded views. Every decoded byte carries a span
// into the current source, so only the credential value is replaced and safe
// percent/JSON spelling around it remains intact.
func scrubEncodedAssignmentsWithEvidence(value string) (string, RedactionEvidence) {
	if value == "" {
		return value, RedactionEvidence{}
	}
	if len(value) > maxScrubInputSize {
		return "REDACTED", RedactionEvidence{}
	}
	var evidence RedactionEvidence
	view := rawEncodedView(value)
	rawRanges := make([]rawSpan, 0, 8)
	for depth := 0; depth <= maxCredentialDecodeDepth; depth++ {
		if depth > 0 {
			view = decodeEncodedViewLayer(view, true)
			if !view.changed {
				break
			}
		}
		valueRanges, viewEvidence := credentialValueRangesForView(view)
		evidence.values = append(evidence.values, viewEvidence.values...)
		for _, candidate := range valueRanges {
			start, end, ok := rawRangeForDecoded(view, candidate.start, candidate.end)
			if !ok || start < 0 || end > len(value) || end <= start {
				continue
			}
			rawRanges = append(rawRanges, rawSpan{start: start, end: end})
		}
		if depth != maxCredentialDecodeDepth {
			continue
		}

		// Inspect one additional decoded view only to distinguish a safe
		// redacted assignment whose delimiter is still encoded from an
		// assignment that is deeper than the supported budget. A value that
		// remains hidden behind another encoding layer is opaque by design.
		probe := decodeEncodedViewLayer(view, true)
		if !probe.changed {
			break
		}
		if probe.changed {
			return "REDACTED", evidence
		}
	}
	return replaceRawCredentialRanges(value, rawRanges), evidence
}

func credentialValueRangesForView(view encodedView) ([]credentialValueRange, RedactionEvidence) {
	canonicalRanges := canonicalCredentialValueRanges(view.text)
	ranges, evidence := regexCredentialValueRanges(view.text, canonicalRanges)
	ranges = append(ranges, canonicalRanges...)
	for _, candidate := range canonicalRanges {
		if candidate.start >= 0 && candidate.end <= len(view.text) && candidate.end > candidate.start {
			evidence.values = append(evidence.values, view.text[candidate.start:candidate.end])
		}
	}
	return ranges, evidence
}

func regexCredentialValueRanges(value string, canonical []credentialValueRange) ([]credentialValueRange, RedactionEvidence) {
	ranges := make([]credentialValueRange, 0, 8)
	var evidence RedactionEvidence
	coverage := newCredentialRangeCoverage(canonical)
	for _, step := range credentialAssignmentSteps() {
		for from := 0; from < len(value); {
			match, ok := nextCredentialMatch(value, step, from)
			if !ok {
				break
			}
			from = match.resume
			if !match.accepted {
				continue
			}
			start := match.start
			if step.expression == schemeSecretAssignment || step.expression == quotedKeySchemeSecretValue {
				// Only the start is used here, so keep the credential end lookup
				// inside this match rather than scanning on to the next break.
				if credentialStart, _, ok := recognizedSchemeCredentialRange(value[:match.end], start, match.end, newBreakCursor(valueBreaks)); ok {
					start = credentialStart
				}
			}
			if match.opener != "" && coverage.covers(value, start, match.end) {
				// The canonical scanner already claimed this whole quoted value,
				// and for authorization keys it keeps a recognized scheme
				// visible. When it did not (for example, a key glued to a
				// non-ASCII letter, or only a nested assignment inside the
				// value), this pass claims the whole quoted value itself.
				continue
			}
			credential := value[start:match.end]
			if shouldSkipCredentialRange(step.expression, credential) {
				// The broad authorization fallback protects custom schemes. A
				// standard scheme has a precise matcher below, so keep its safe
				// suffix/context instead of discarding the rest of the line.
				continue
			}
			if credential != "REDACTED" {
				ranges = append(ranges, credentialValueRange{start: start, end: match.end})
				evidence.values = append(evidence.values, credential)
			}
		}
	}
	return ranges, evidence
}

// credentialRangeCoverage answers whether one range covers a span. Ranges are
// sorted by start with a running maximum end, so each query is a binary
// search rather than a scan of every range.
type credentialRangeCoverage struct {
	starts  []int
	maxEnds []int
}

func newCredentialRangeCoverage(ranges []credentialValueRange) credentialRangeCoverage {
	sorted := slices.Clone(ranges)
	slices.SortFunc(sorted, func(left, right credentialValueRange) int {
		return left.start - right.start
	})
	coverage := credentialRangeCoverage{starts: make([]int, len(sorted)), maxEnds: make([]int, len(sorted))}
	maxEnd := 0
	for index, candidate := range sorted {
		maxEnd = max(maxEnd, candidate.end)
		coverage.starts[index] = candidate.start
		coverage.maxEnds[index] = maxEnd
	}
	return coverage
}

// covers reports whether one range spans value[start:end]. A recognized
// scheme word and the space after it may stay outside the range, as the
// canonical scanner keeps them visible for authorization keys.
func (coverage credentialRangeCoverage) covers(value string, start, end int) bool {
	limit := start
	if hasRecognizedCredentialScheme(value[start:end]) {
		limit = skipCredentialSpace(value[:end], credentialWordEnd(value, skipCredentialSpace(value[:end], start), end))
	}
	count, _ := slices.BinarySearch(coverage.starts, limit+1)
	return count > 0 && coverage.maxEnds[count-1] >= end
}

func credentialPrefixEnd(index []int, group, valueLength int) (int, bool) {
	position := group * 2
	if position < 0 || position+1 >= len(index) || len(index) < 2 || index[1] < 0 || index[position] < 0 || index[position+1] < 0 {
		return 0, false
	}
	prefixEnd := index[position+1]
	return prefixEnd, prefixEnd < valueLength && prefixEnd < index[1]
}

func shouldSkipCredentialRange(expression *regexp.Regexp, credential string) bool {
	if expression == strongCredentialAssignment {
		return hasRecognizedCredentialScheme(credential)
	}
	return (expression == bareSecretEquals || expression == bareSecretColon) &&
		IsCredentialScheme(strings.TrimSpace(credential))
}

func replaceRawCredentialRanges(value string, rawRanges []rawSpan) string {
	if len(rawRanges) == 0 {
		return value
	}
	sort.Slice(rawRanges, func(left, right int) bool {
		if rawRanges[left].start != rawRanges[right].start {
			return rawRanges[left].start < rawRanges[right].start
		}
		return rawRanges[left].end > rawRanges[right].end
	})
	var scrubbed strings.Builder
	scrubbed.Grow(len(value))
	last := 0
	changed := false
	for _, candidate := range rawRanges {
		if candidate.start < last {
			// Decoded views can produce partially overlapping ranges. Keep
			// their full union redacted, including any later range's tail.
			last = max(last, candidate.end)
			continue
		}
		scrubbed.WriteString(value[last:candidate.start])
		scrubbed.WriteString("REDACTED")
		last = candidate.end
		changed = true
	}
	if !changed {
		return value
	}
	scrubbed.WriteString(value[last:])
	return scrubbed.String()
}

// canonicalCredentialValueRanges catches bounded key obfuscation such as
// "to\u200bken=..." after a decoded view has been built. Format/default-
// ignorable runes are removed only while comparing the key; the source text
// and all unrelated prose remain byte-for-byte untouched.
func canonicalCredentialValueRanges(value string) []credentialValueRange {
	ranges := make([]credentialValueRange, 0, 2)
	ends := assignmentEnds{value: newBreakCursor(valueBreaks), authorization: newBreakCursor(authorizationBreaks)}
	for delimiter := 0; delimiter < len(value); delimiter++ {
		if value[delimiter] != '=' && value[delimiter] != ':' {
			continue
		}
		if candidate, ok := canonicalCredentialRangeAt(value, delimiter, ends); ok {
			ranges = append(ranges, candidate)
		}
	}
	return ranges
}

const (
	// valueBreaks end an unquoted assignment value. Authorization values keep
	// their spaces and run to the end of the line or query parameter.
	valueBreaks         = " \t\r\n,;&}"
	authorizationBreaks = "\r\n&"
)

// assignmentEnds holds the cursors one canonical scan uses to find where
// unquoted values end.
type assignmentEnds struct {
	value         *breakCursor
	authorization *breakCursor
}

// breakCursor returns the first break byte at or after a position.
// Adjacent assignments can share one unbroken value, and rescanning it for
// every delimiter made the canonical scan quadratic. That scan never asks for
// a position more than one byte before the furthest it has asked for, so
// remembering the break-free span found last keeps the total work linear.
type breakCursor struct {
	breaks string
	from   int // value[from:at] holds no break byte
	at     int // the first break at or after from, or len(value)
}

func newBreakCursor(breaks string) *breakCursor {
	return &breakCursor{breaks: breaks, at: -1}
}

func (cursor *breakCursor) next(value string, start int) int {
	switch {
	case start > cursor.at:
		cursor.from, cursor.at = start, len(value)
		if index := strings.IndexAny(value[start:], cursor.breaks); index >= 0 {
			cursor.at = start + index
		}
	case start < cursor.from:
		if index := strings.IndexAny(value[start:cursor.from], cursor.breaks); index >= 0 {
			return start + index
		}
		cursor.from = start
	}
	return cursor.at
}

// valueEnd matches assignmentValueEnd for a cursor over valueBreaks. A quoted
// scan stops at the next unescaped quote of its kind, and every quoted value
// opens with one, so quoted scans of different delimiters do not overlap.
func (cursor *breakCursor) valueEnd(value string, start int, quoted bool) int {
	if quoted && isQuotedValueStart(value, start) {
		return assignmentValueEnd(value, start, true)
	}
	return cursor.next(value, start)
}

func canonicalCredentialRangeAt(value string, delimiter int, ends assignmentEnds) (credentialValueRange, bool) {
	keyStart, keyEnd, quoted := assignmentKeyBounds(value, delimiter)
	if !validCanonicalAssignmentKey(value, keyStart, keyEnd, quoted) {
		return credentialValueRange{}, false
	}
	key := ""
	if !isOversizedAssignmentKey(keyStart, keyEnd) {
		key = canonicalCredentialKey(value[keyStart:keyEnd])
	}
	valueStart := skipCredentialSpace(value, delimiter+1)
	if valueStart >= len(value) {
		return credentialValueRange{}, false
	}
	openerWidth := quoteOpenerWidth(value, valueStart)
	valueQuoted := openerWidth > 0
	valueEnd := ends.value.valueEnd(value, valueStart, valueQuoted)
	opener := valueStart - 1
	if valueQuoted {
		// Keep the string delimiters byte-for-byte; only the value inside
		// them is a replacement candidate.
		opener = valueStart
		valueStart += openerWidth
	}
	if isAuthorizationKey(key) {
		valueStart, valueEnd = authorizationValueRange(value, opener, valueStart, valueEnd, quoted || valueQuoted, ends)
	}
	if valueEnd <= valueStart || value[valueStart:valueEnd] == "REDACTED" {
		return credentialValueRange{}, false
	}
	return credentialValueRange{start: valueStart, end: valueEnd}, true
}

func validCanonicalAssignmentKey(value string, start, end int, quoted bool) bool {
	if start < 0 || end <= start || end > len(value) {
		return false
	}
	if quoted && isOversizedAssignmentKey(start, end) {
		// assignmentKeyBounds stopped looking for the opening quote. Treat the
		// key as sensitive, as isSensitiveParam does for keys this large.
		return true
	}
	if !quoted && start > 0 {
		previous, _ := utf8.DecodeLastRuneInString(value[:start])
		if isCredentialKeyRune(previous) || previous == '/' || previous == '\\' {
			return false
		}
	}
	return isCanonicalCredentialKey(canonicalCredentialKey(value[start:end]))
}

func skipCredentialSpace(value string, start int) int {
	for start < len(value) {
		runeValue, width := utf8.DecodeRuneInString(value[start:])
		if !unicode.IsSpace(runeValue) {
			break
		}
		start += width
	}
	return start
}

func isQuotedValueStart(value string, start int) bool {
	return quoteOpenerWidth(value, start) > 0
}

// maxQuoteEscapeDepth bounds how many backslashes may escape a quote that
// opens a value, as in JSON nested inside JSON (password=\\\"...\\\").
const maxQuoteEscapeDepth = 8

// quoteOpenerWidth returns the width of a quote that opens a value at start:
// 1 for '"' or '\”, or 1 plus the number of backslashes for a quote escaped
// once or more, as written inside (nested) JSON or C string literals. It is 0
// when the value is not quoted.
func quoteOpenerWidth(value string, start int) int {
	if start < 0 || start >= len(value) {
		return 0
	}
	run := 0
	for start+run < len(value) && value[start+run] == '\\' && run <= maxQuoteEscapeDepth {
		run++
	}
	if run > maxQuoteEscapeDepth || start+run >= len(value) {
		return 0
	}
	if quote := value[start+run]; quote != '"' && quote != '\'' {
		return 0
	}
	if run > 0 && start > 0 && value[start-1] == '\\' {
		// The backslashes continue an earlier run, so they do not open a value.
		return 0
	}
	return run + 1
}

// quotedValueClose finds the closing delimiter of the quoted value that opens
// at start and returns where it begins and its width. A plain quote closes at
// the next unescaped quote of its kind. A quote escaped by k backslashes
// closes at the next quote of its kind escaped by exactly k backslashes, or,
// without a width, where a quote escaped by fewer ends an enclosing string.
// An unterminated value runs to the end of the text.
func quotedValueClose(value string, start int) (int, int) {
	width := quoteOpenerWidth(value, start)
	if width == 0 {
		return start, 0
	}
	depth := width - 1
	quote := value[start+depth]
	for index := start + width; index < len(value); index++ {
		if value[index] != quote {
			continue
		}
		if depth == 0 {
			if !isEscapedByte(value, index) {
				return index, 1
			}
			continue
		}
		backslashes := 0
		for backslashes <= depth && index-backslashes-1 >= start+width && value[index-backslashes-1] == '\\' {
			backslashes++
		}
		switch {
		case backslashes == depth:
			return index - depth, width
		case backslashes < depth:
			return index, 0
		}
	}
	return len(value), 0
}

func isAuthorizationKey(value string) bool {
	return value == "authorization" || value == "proxy-authorization" || value == "auth"
}

func authorizationValueRange(value string, opener, start, end int, quoted bool, ends assignmentEnds) (int, int) {
	if !quoted {
		end = ends.authorization.next(value, start)
	}
	if schemeStart, schemeEnd, ok := recognizedSchemeCredentialRange(value, start, end, ends.value); ok {
		return schemeStart, schemeEnd
	}
	if quoted {
		return start, ends.value.valueEnd(value, opener, true)
	}
	return start, end
}

func hasRecognizedCredentialScheme(value string) bool {
	start := skipCredentialSpace(value, 0)
	end := credentialWordEnd(value, start, len(value))
	return end > start && IsCredentialScheme(value[start:end])
}

// maxCredentialSchemeBytes bounds the scheme word scan. strings.EqualFold
// matches only words with as many runes as a scheme, so once a word has more
// runes than the longest scheme it cannot be one.
var maxCredentialSchemeBytes = func() int {
	longest := 0
	for _, scheme := range credentialSchemes {
		longest = max(longest, utf8.RuneCountInString(scheme))
	}
	return (longest + 1) * utf8.UTFMax
}()

func recognizedSchemeCredentialRange(value string, start, end int, valueEnds *breakCursor) (int, int, bool) {
	if start < 0 || end <= start || end > len(value) {
		return 0, 0, false
	}
	schemeStart := skipCredentialSpace(value[:end], start)
	schemeEnd := credentialWordEnd(value, schemeStart, min(end, schemeStart+maxCredentialSchemeBytes))
	if schemeEnd == schemeStart || !IsCredentialScheme(value[schemeStart:schemeEnd]) {
		return 0, 0, false
	}
	credentialStart := skipCredentialSpace(value[:end], schemeEnd)
	if credentialStart >= end {
		return 0, 0, false
	}
	credentialEnd := min(valueEnds.next(value, credentialStart), end)
	if credentialEnd <= credentialStart {
		return 0, 0, false
	}
	return credentialStart, credentialEnd, true
}

func credentialWordEnd(value string, start, limit int) int {
	end := start
	for end < limit {
		runeValue, width := utf8.DecodeRuneInString(value[end:limit])
		if unicode.IsSpace(runeValue) || runeValue == ',' || runeValue == ';' || runeValue == '}' {
			break
		}
		end += width
	}
	return end
}

func assignmentKeyBounds(value string, delimiter int) (int, int, bool) {
	end := delimiter
	for end > 0 {
		runeValue, width := utf8.DecodeLastRuneInString(value[:end])
		if !unicode.IsSpace(runeValue) {
			break
		}
		end -= width
	}
	if end <= 0 {
		return 0, 0, false
	}
	if value[end-1] == '"' || value[end-1] == '\'' {
		return quotedAssignmentKeyBounds(value, end-1)
	}
	start := end
	for start > 0 {
		runeValue, width := utf8.DecodeLastRuneInString(value[:start])
		if !isCredentialKeyRune(runeValue) {
			break
		}
		start -= width
		if delimiter-start > maxCredentialKeyRunes*utf8.UTFMax {
			return 0, 0, false
		}
	}
	return start, end, false
}

// quotedAssignmentKeyBounds finds the opening quote of a key whose closing
// quote is value[closing]. It looks back only as far as the longest key the
// scan canonicalizes; a key that would be longer comes back as a span just
// over that budget, which callers treat as sensitive. An unbounded search
// would rescan the text for every delimiter after an escaped quote.
func quotedAssignmentKeyBounds(value string, closing int) (int, int, bool) {
	floor := max(0, closing-maxCredentialKeyRunes*utf8.UTFMax-1)
	for search := closing; search > floor; {
		start := strings.LastIndexByte(value[floor:search], value[closing])
		if start < 0 {
			break
		}
		start += floor
		if !isEscapedByte(value, start) {
			return start + 1, closing, true
		}
		search = start
	}
	if floor > 0 {
		return floor, closing, true
	}
	return 0, 0, false
}

func isOversizedAssignmentKey(start, end int) bool {
	return end-start > maxCredentialKeyRunes*utf8.UTFMax
}

func isEscapedByte(value string, index int) bool {
	backslashes := 0
	for index > 0 && value[index-1] == '\\' {
		backslashes++
		index--
	}
	return backslashes%2 == 1
}

func isCredentialKeyRune(value rune) bool {
	return unicode.IsLetter(value) || unicode.IsNumber(value) || unicode.Is(unicode.Cf, value) || value == '_' || value == '-'
}

func canonicalCredentialKey(value string) string {
	value = strings.TrimSpace(value)
	var canonical strings.Builder
	for _, runeValue := range value {
		if unicode.Is(unicode.Cf, runeValue) {
			continue
		}
		canonical.WriteRune(unicode.ToLower(runeValue))
	}
	return canonical.String()
}

var canonicalCredentialSuffix = regexp.MustCompile(`^(?:[a-z0-9_-]+(?:token|password|secret|signature)|` + credentialKeySuffix + `)$`)

func isCanonicalCredentialKey(value string) bool {
	return isSensitiveParam(value) || canonicalCredentialSuffix.MatchString(value)
}

var exactSensitiveAssignmentKey = regexp.MustCompile(`^` + sensitiveAssignmentKey + `$`)

// IsCredentialKey reports whether key names a credential in structured data,
// such as a JSON object member, using the same key names that free-form
// assignment scrubbing treats as credential-bearing (token, password,
// authorization, cookie, *_secret, api_key, ...). Callers redact the whole
// value under such a key, since the value alone may look harmless.
func IsCredentialKey(key string) bool {
	canonical := canonicalCredentialKey(key)
	return isCanonicalCredentialKey(canonical) || exactSensitiveAssignmentKey.MatchString(canonical)
}

func assignmentValueEnd(value string, start int, quoted bool) int {
	if quoted && isQuotedValueStart(value, start) {
		end, _ := quotedValueClose(value, start)
		return end
	}
	for index := start; index < len(value); index++ {
		switch value[index] {
		case ' ', '\t', '\r', '\n', ',', ';', '&', '}':
			return index
		}
	}
	return len(value)
}
