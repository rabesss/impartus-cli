package events

import (
	"encoding/json"

	"github.com/rabesss/impartus-cli/internal/secrets"
)

// redactedValue replaces every string under a credential object key.
const redactedValue = "REDACTED"

// marshalScrubbedEvent uses encoding/json's existing contract for arbitrary
// Details values, including custom marshalers and cycle/unsupported-type errors.
// It then replaces only credential-bearing JSON strings, including object keys.
// A member whose key names a credential (password, token, authorization,
// cookie, ...; see secrets.IsCredentialKey) has every string in its value
// replaced whole, including strings inside an array or object value such as
// an http.Header, because the value alone may look harmless. Keeping the
// remaining bytes preserves numeric precision, nulls, field order, and even
// duplicate keys without a recursive walk or a lossy map round trip.
func marshalScrubbedEvent(event Event) (json.RawMessage, error) {
	encoded, err := json.Marshal(event)
	if err != nil {
		return nil, err
	}
	rewriter := jsonStringRewriter{encoded: encoded}
	for start := 0; start < len(encoded); start++ {
		if encoded[start] != '"' {
			continue
		}
		end := jsonStringEnd(encoded, start)
		value, err := decodeJSONString(encoded[start : end+1])
		if err != nil {
			return nil, err
		}
		if safe := secrets.Scrub(value); safe != value {
			if err := rewriter.replace(start, end, safe); err != nil {
				return nil, err
			}
		}
		start = end
		// json.Marshal emits no whitespace, so an object key is a string
		// followed directly by ':'.
		if end+1 >= len(encoded) || encoded[end+1] != ':' || !secrets.IsCredentialKey(value) {
			continue
		}
		valueStart := end + 2
		valueEnd := jsonValueEnd(encoded, valueStart)
		if err := rewriter.redactStrings(valueStart, valueEnd); err != nil {
			return nil, err
		}
		start = valueEnd - 1
	}
	return rewriter.result(), nil
}

// jsonStringRewriter builds the scrubbed document from left-to-right
// replacements of whole JSON string tokens.
type jsonStringRewriter struct {
	encoded   []byte
	scrubbed  []byte
	unchanged int
}

// replace substitutes the JSON string token encoded[start:end+1] with safe.
func (r *jsonStringRewriter) replace(start, end int, safe string) error {
	replacement, err := json.Marshal(safe)
	if err != nil {
		return err
	}
	r.scrubbed = append(r.scrubbed, r.encoded[r.unchanged:start]...)
	r.scrubbed = append(r.scrubbed, replacement...)
	r.unchanged = end + 1
	return nil
}

// redactStrings replaces every string value in encoded[start:end] with
// redactedValue. Object keys inside it are kept, scrubbed like any other key.
func (r *jsonStringRewriter) redactStrings(start, end int) error {
	for index := start; index < end; index++ {
		if r.encoded[index] != '"' {
			continue
		}
		stringEnd := jsonStringEnd(r.encoded, index)
		if stringEnd+1 < end && r.encoded[stringEnd+1] == ':' {
			key, err := decodeJSONString(r.encoded[index : stringEnd+1])
			if err != nil {
				return err
			}
			if safe := secrets.Scrub(key); safe != key {
				if err := r.replace(index, stringEnd, safe); err != nil {
					return err
				}
			}
		} else if string(r.encoded[index:stringEnd+1]) != `"`+redactedValue+`"` {
			if err := r.replace(index, stringEnd, redactedValue); err != nil {
				return err
			}
		}
		index = stringEnd
	}
	return nil
}

func (r *jsonStringRewriter) result() json.RawMessage {
	if r.unchanged == 0 {
		return r.encoded
	}
	return append(r.scrubbed, r.encoded[r.unchanged:]...)
}

// jsonStringEnd returns the index of the closing quote of the JSON string
// that opens at start. Marshal has validated the JSON, so every string and
// escape terminates; escaped bytes are skipped to tell literal quotes from
// delimiters.
func jsonStringEnd(encoded []byte, start int) int {
	end := start + 1
	for encoded[end] != '"' {
		if encoded[end] == '\\' {
			end++
		}
		end++
	}
	return end
}

// jsonValueEnd returns the index just past the JSON value that starts at
// start in Marshal's compact, validated output.
func jsonValueEnd(encoded []byte, start int) int {
	switch encoded[start] {
	case '"':
		return jsonStringEnd(encoded, start) + 1
	case '{', '[':
		depth := 0
		for index := start; index < len(encoded); index++ {
			switch encoded[index] {
			case '"':
				index = jsonStringEnd(encoded, index)
			case '{', '[':
				depth++
			case '}', ']':
				depth--
				if depth == 0 {
					return index + 1
				}
			}
		}
		return len(encoded)
	default:
		index := start
		for index < len(encoded) && encoded[index] != ',' && encoded[index] != '}' && encoded[index] != ']' {
			index++
		}
		return index
	}
}

func decodeJSONString(token []byte) (string, error) {
	var value string
	err := json.Unmarshal(token, &value)
	return value, err
}
