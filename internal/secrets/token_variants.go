package secrets

import (
	"encoding/base64"
	"encoding/json"
	"net/url"
	"slices"
	"sort"
	"strings"
	"unicode/utf8"
)

// RedactWithToken scrubs free-form text and the caller-provided token. It is
// intended for errors whose URL may have been rewritten by a redirect.
func RedactWithToken(value, token string) string {
	return replaceTokenVariants(Scrub(value), token)
}

// ContainsToken reports whether value carries any representation of token
// that RedactWithToken would remove. Unlike RedactWithToken it ignores other
// credential-shaped text, so request policy can tell the caller's own token
// apart from unrelated parameters such as a CDN signature, and it does not
// report a large value as carrying the token because of its size alone.
func ContainsToken(value, token string) bool {
	return containsTokenVariant(value, token)
}

func replaceTokenVariants(value, token string) string {
	if len(strings.TrimSpace(token)) > maxTokenVariantInputSize {
		if value == "" {
			return value
		}
		// Do not attempt partial matching of an oversized credential. A JSON,
		// percent, or mixed-encoding spelling can be a prefix of the token, so
		// retain only a fixed marker for this hostile-size input.
		return "REDACTED"
	}
	if value == "" {
		return value
	}
	// Variant generation includes percent and JSON spellings. Do not spend a
	// bounded-but-expensive scan over an arbitrarily large diagnostic before
	// reaching the fail-safe: preserving a large unknown representation could
	// leak a credential that is hidden behind an encoding not in the catalog.
	if len(value) > maxEncodedTokenViewSize {
		return "REDACTED"
	}
	redacted := replaceTokenVariantsDirect(value, token)
	rawChanged := redacted != value
	decodedChanged := false
	// URL parsers and upstream diagnostics can percent-encode only selected
	// bytes (for example, "a%62c"). Inspect a small, bounded number of decoded
	// views so mixed encodings are covered without enumerating combinations.
	candidate := redacted
	for depth := 0; depth < maxRawPercentDecodeDepth; depth++ {
		decoded, changed := decodePercentEscapes(candidate)
		if !changed {
			break
		}
		decodedRedacted := replaceTokenVariantsDirect(decoded, token)
		if decodedRedacted != decoded {
			decodedChanged = true
		}
		candidate = decodedRedacted
	}
	// A representation that is still changing after the decode budget is
	// exhausted is intentionally opaque. Returning the original value here
	// would make a deep percent-encoding an escape hatch around token removal.
	if _, changed := decodePercentEscapes(candidate); changed {
		return "REDACTED"
	}
	if decodedChanged {
		return candidate
	}
	if rawChanged {
		return redacted
	}
	return value
}

const (
	maxTokenVariantInputSize = 4 * 1024
	maxTokenVariantCount     = 128
)

const maxEncodedTokenViewSize = 64 * 1024

func replaceTokenVariantsDirect(value, token string) string {
	variants := tokenVariants(token)
	for _, variant := range variants {
		if variant == "" {
			continue
		}
		// Credentials are case-sensitive. In particular, case-folding Unicode
		// before indexing the original byte string can splice at the wrong byte
		// offsets and leak or corrupt adjacent text. Authentication schemes are
		// handled by the free-form assignment rules; the credential itself is
		// always matched byte-for-byte.
		value = strings.ReplaceAll(value, variant, "REDACTED")
		value = replaceJSONEscapedToken(value, variant)
	}
	return value
}

func tokenVariants(token string) []string {
	trimmed := strings.TrimSpace(token)
	if trimmed == "" {
		return nil
	}
	values := []string{trimmed}
	bare := trimmed
	fields := strings.Fields(trimmed)
	if len(fields) >= 2 && strings.EqualFold(fields[0], "bearer") {
		bare = strings.TrimSpace(strings.TrimPrefix(trimmed, fields[0]))
		values = append(values, bare)
	} else if len(trimmed) <= maxTokenVariantInputSize {
		values = append(values, "Bearer "+trimmed)
	}
	if len(trimmed) > maxTokenVariantInputSize {
		// Keep the raw (and, for Bearer input, stripped) spellings only. URL and
		// JSON expansion of a multi-megabyte token would turn one attacker-sized
		// value into hundreds of megabytes of transient allocations. The raw
		// value is still enough to redact the ordinary presentation directly.
		return values
	}
	// A token can be copied through more than one URL parser before it reaches
	// an error string. Keep the expansion bounded while covering the raw,
	// standard query/path, fully percent-encoded, and twice-encoded forms.
	const maxEncodingDepth = 2
	variants := make([]string, 0, maxTokenVariantCount)
	seen := make(map[string]struct{}, maxTokenVariantCount)
	for _, value := range values {
		frontier := []string{value}
		for depth := 0; depth <= maxEncodingDepth; depth++ {
			next := expandTokenVariantFrontier(frontier, depth, &variants, seen)
			if len(variants) >= maxTokenVariantCount {
				break
			}
			frontier = next
		}
		if len(variants) >= maxTokenVariantCount {
			break
		}
	}
	appendBase64TokenVariants(values, bare, &variants, seen)
	// Replace longer encodings first. This prevents a shorter representation
	// from consuming part of a longer, still-secret representation.
	sort.SliceStable(variants, func(left, right int) bool {
		return len(variants[left]) > len(variants[right])
	})
	return variants
}

// appendBase64TokenVariants adds the variants of a bearer that a media URL
// carries base64- or base64url-encoded in a query value or path segment, which
// decodes trivially back to the token. Each base spelling's whole-value
// encodings get one URL/JSON escaping level, so padded and alphabet bytes
// (=, +, /) also match when escaped. Matching stays whole-value: no alignment
// inside larger base64 blobs. The scheme is case-insensitive, so the encoded
// header value may spell it in any common case.
func appendBase64TokenVariants(values []string, bare string, variants *[]string, seen map[string]struct{}) {
	base64Values := slices.Clone(values)
	for _, scheme := range []string{"Bearer ", "bearer ", "BEARER "} {
		if !slices.Contains(base64Values, scheme+bare) {
			base64Values = append(base64Values, scheme+bare)
		}
	}
	for _, value := range base64Values {
		for _, encoded := range base64TokenEncodings(value) {
			if len(*variants) >= maxTokenVariantCount {
				return
			}
			expandTokenVariantFrontier(
				expandTokenVariantFrontier([]string{encoded}, 1, variants, seen),
				2, variants, seen,
			)
		}
	}
}

func expandTokenVariantFrontier(
	frontier []string,
	depth int,
	variants *[]string,
	seen map[string]struct{},
) []string {
	next := make([]string, 0, len(frontier)*4)
	for _, candidate := range frontier {
		if candidate != "" {
			if _, ok := seen[candidate]; !ok {
				seen[candidate] = struct{}{}
				*variants = append(*variants, candidate)
				if len(*variants) >= maxTokenVariantCount {
					break
				}
			}
		}
		if depth == 2 {
			continue
		}
		next = append(next,
			url.QueryEscape(candidate),
			url.PathEscape(candidate),
			fullyPercentEncodeToken(candidate),
			jsonEscapeToken(candidate),
		)
	}
	return next
}

// base64TokenEncodings returns the standard and URL-safe base64 spellings of
// value, padded and unpadded. Padding-free values are listed once.
func base64TokenEncodings(value string) []string {
	encodings := make([]string, 0, 4)
	for _, encoding := range []*base64.Encoding{
		base64.StdEncoding, base64.RawStdEncoding, base64.URLEncoding, base64.RawURLEncoding,
	} {
		encoded := encoding.EncodeToString([]byte(value))
		duplicate := false
		for _, existing := range encodings {
			duplicate = duplicate || existing == encoded
		}
		if !duplicate {
			encodings = append(encodings, encoded)
		}
	}
	return encodings
}

func fullyPercentEncodeToken(value string) string {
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

func jsonEscapeToken(value string) string {
	escaped, err := json.Marshal(value)
	if err != nil || len(escaped) < 2 {
		return ""
	}
	return string(escaped[1 : len(escaped)-1])
}

// replaceJSONEscapedToken removes token occurrences represented by any valid
// JSON escape spelling. It decodes once into a contiguous view and keeps one
// source span per decoded byte, so matching is linear in the diagnostic and a
// replacement never splits a UTF-8 sequence or leaves the escaped spelling
// behind. The caller caps the diagnostic size before entering this helper.
func replaceJSONEscapedToken(value, token string) string {
	if value == "" || token == "" || !strings.Contains(value, "\\") {
		return value
	}
	view := decodeEncodedViewLayer(rawEncodedView(value), false)
	if !view.changed {
		return value
	}
	return replaceEncodedViewMatches(value, view, []string{token}, "REDACTED")
}

type rawSpan struct {
	start int
	end   int
}

type encodedView struct {
	text    string
	spans   []rawSpan
	changed bool
}

func rawEncodedView(value string) encodedView {
	spans := make([]rawSpan, len(value))
	for index := range spans {
		spans[index] = rawSpan{start: index, end: index + 1}
	}
	return encodedView{text: value, spans: spans}
}

// decodeEncodedViewLayer decodes one bounded layer of percent and JSON
// escapes. Percent decoding is intentionally byte-oriented, matching URL
// escaping even when the resulting free-form value is not valid UTF-8. JSON
// escapes can expand to several UTF-8 bytes; all of those bytes share the
// source span of the original escape.
func decodeEncodedViewLayer(source encodedView, decodePercent bool) encodedView {
	if source.text == "" || len(source.spans) != len(source.text) {
		return source
	}
	decoded := make([]byte, 0, len(source.text))
	spans := make([]rawSpan, 0, len(source.text))
	changed := false
	for index := 0; index < len(source.text); {
		if decodePercent && source.text[index] == '%' && index+2 < len(source.text) {
			high, highOK := percentNibble(source.text[index+1])
			low, lowOK := percentNibble(source.text[index+2])
			if highOK && lowOK {
				decoded = append(decoded, high<<4|low)
				spans = append(spans, combineRawSpans(source.spans[index], source.spans[index+2]))
				index += 3
				changed = true
				continue
			}
		}
		before := len(decoded)
		var width int
		var ok bool
		decoded, width, ok = appendJSONEscape(decoded, source.text, index)
		if ok {
			span := combineRawSpans(source.spans[index], source.spans[index+width-1])
			for range decoded[before:] {
				spans = append(spans, span)
			}
			index += width
			changed = true
			continue
		}
		decoded = append(decoded, source.text[index])
		spans = append(spans, source.spans[index])
		index++
	}
	if !changed {
		return encodedView{text: source.text, spans: source.spans, changed: false}
	}
	return encodedView{text: string(decoded), spans: spans, changed: true}
}

func combineRawSpans(first, last rawSpan) rawSpan {
	return rawSpan{start: first.start, end: last.end}
}

func replaceEncodedViewMatches(value string, view encodedView, needles []string, replacement string) string {
	if value == "" || view.text == "" || len(view.spans) != len(view.text) {
		return value
	}
	matches := findEncodedViewMatches(view.text, needles)
	if len(matches) == 0 {
		return value
	}
	sort.Slice(matches, func(left, right int) bool {
		if matches[left].start != matches[right].start {
			return matches[left].start < matches[right].start
		}
		return matches[left].end > matches[right].end
	})
	return replaceEncodedViewRanges(value, view, matches, replacement)
}

type encodedMatch struct{ start, end int }

func findEncodedViewMatches(value string, needles []string) []encodedMatch {
	matches := make([]encodedMatch, 0, len(needles))
	for _, needle := range needles {
		if needle == "" {
			continue
		}
		for searchFrom := 0; searchFrom <= len(value)-len(needle); {
			index := strings.Index(value[searchFrom:], needle)
			if index < 0 {
				break
			}
			index += searchFrom
			matches = append(matches, encodedMatch{start: index, end: index + len(needle)})
			searchFrom = index + len(needle)
		}
	}
	return matches
}

func replaceEncodedViewRanges(value string, view encodedView, matches []encodedMatch, replacement string) string {
	var scrubbed strings.Builder
	scrubbed.Grow(len(value))
	lastRaw := 0
	changed := false
	lastDecodedEnd := 0
	for _, candidate := range matches {
		if candidate.start < lastDecodedEnd || candidate.start < 0 || candidate.end > len(view.spans) {
			continue
		}
		rawStart, rawEnd, ok := rawRangeForDecoded(view, candidate.start, candidate.end)
		if !ok || rawStart < lastRaw || rawEnd <= rawStart || rawStart < 0 || rawEnd > len(value) {
			continue
		}
		scrubbed.WriteString(value[lastRaw:rawStart])
		scrubbed.WriteString(replacement)
		lastRaw = rawEnd
		lastDecodedEnd = candidate.end
		changed = true
	}
	if !changed {
		return value
	}
	scrubbed.WriteString(value[lastRaw:])
	return scrubbed.String()
}

func rawRangeForDecoded(view encodedView, start, end int) (int, int, bool) {
	if start < 0 || end <= start || end > len(view.spans) {
		return 0, 0, false
	}
	first := view.spans[start]
	last := view.spans[end-1]
	if first.start < 0 || last.end <= first.start {
		return 0, 0, false
	}
	return first.start, last.end, true
}

func appendJSONEscape(dst []byte, value string, index int) ([]byte, int, bool) {
	if index < 0 || index+1 >= len(value) || value[index] != '\\' {
		return dst, 0, false
	}
	escapeWidth := 2
	switch value[index+1] {
	case '"':
		dst = append(dst, '"')
	case '\\':
		dst = append(dst, '\\')
	case '/':
		dst = append(dst, '/')
	case 'b':
		dst = append(dst, '\b')
	case 'f':
		dst = append(dst, '\f')
	case 'n':
		dst = append(dst, '\n')
	case 'r':
		dst = append(dst, '\r')
	case 't':
		dst = append(dst, '\t')
	case 'u':
		code, width, ok := decodeJSONCodePoint(value, index)
		if !ok {
			return dst, 0, false
		}
		escapeWidth = width
		decodedRune := utf8.RuneError
		if code <= utf8.MaxRune {
			decodedRune = rune(code)
		}
		var encoded [utf8.UTFMax]byte
		count := utf8.EncodeRune(encoded[:], decodedRune)
		dst = append(dst, encoded[:count]...)
	default:
		return dst, 0, false
	}
	return dst, escapeWidth, true
}

func decodeJSONCodePoint(value string, index int) (uint32, int, bool) {
	if index+6 > len(value) {
		return 0, 0, false
	}
	code, ok := parseJSONHex4(value[index+2 : index+6])
	if !ok {
		return 0, 0, false
	}
	if isJSONHighSurrogate(code) && index+12 <= len(value) && value[index+6] == '\\' && value[index+7] == 'u' {
		low, lowOK := parseJSONHex4(value[index+8 : index+12])
		if lowOK && isJSONLowSurrogate(low) {
			combined := uint32(0x10000) + (uint32(code-0xd800)<<10 | uint32(low-0xdc00))
			return combined, 12, true
		}
	}
	if isJSONSurrogate(code) {
		// encoding/json replaces an unpaired surrogate with U+FFFD. Match
		// that behavior instead of emitting invalid UTF-8.
		code = 0xfffd
	}
	return uint32(code), 6, true
}

func parseJSONHex4(value string) (uint16, bool) {
	if len(value) != 4 {
		return 0, false
	}
	var result uint16
	for index := 0; index < len(value); index++ {
		nibble, ok := percentNibble(value[index])
		if !ok {
			return 0, false
		}
		result = result<<4 | uint16(nibble)
	}
	return result, true
}

func isJSONHighSurrogate(value uint16) bool { return value >= 0xd800 && value <= 0xdbff }
func isJSONLowSurrogate(value uint16) bool  { return value >= 0xdc00 && value <= 0xdfff }
func isJSONSurrogate(value uint16) bool     { return value >= 0xd800 && value <= 0xdfff }
