package events

import (
	"encoding/json"
	"strings"

	"github.com/rabesss/impartus-cli/internal/secrets"
)

// redactedMemberValue replaces a string value whose object key marks it as a
// credential when the key-aware scrub also rewrote the key.
const redactedMemberValue = "REDACTED"

// marshalScrubbedEvent uses encoding/json's existing contract for arbitrary
// Details values, including custom marshalers and cycle/unsupported-type errors.
// It then replaces only credential-bearing JSON strings, including object keys.
// A string value is also judged with its object key, so {"password":"..."}
// is scrubbed although the value alone looks harmless. Keeping the remaining
// bytes preserves numeric precision, nulls, field order, and even duplicate
// keys without a recursive walk or a lossy map round trip.
func marshalScrubbedEvent(event Event) (json.RawMessage, error) {
	encoded, err := json.Marshal(event)
	if err != nil {
		return nil, err
	}
	var scrubbed []byte
	unchanged := 0
	replace := func(start, end int, safe string) error {
		replacement, err := json.Marshal(safe)
		if err != nil {
			return err
		}
		scrubbed = append(scrubbed, encoded[unchanged:start]...)
		scrubbed = append(scrubbed, replacement...)
		unchanged = end + 1
		return nil
	}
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
			if replaceErr := replace(start, end, safe); replaceErr != nil {
				return nil, replaceErr
			}
		}
		start = end
		// json.Marshal emits no whitespace, so an object key is a string
		// followed directly by ':'. Judge a string member value with its key.
		if end+2 >= len(encoded) || encoded[end+1] != ':' || encoded[end+2] != '"' {
			continue
		}
		valueStart := end + 2
		valueEnd := jsonStringEnd(encoded, valueStart)
		memberValue, err := decodeJSONString(encoded[valueStart : valueEnd+1])
		if err != nil {
			return nil, err
		}
		if safe := scrubMemberValue(value, memberValue); safe != memberValue {
			if replaceErr := replace(valueStart, valueEnd, safe); replaceErr != nil {
				return nil, replaceErr
			}
		}
		start = valueEnd
	}
	if unchanged == 0 {
		return encoded, nil
	}
	return append(scrubbed, encoded[unchanged:]...), nil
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

func decodeJSONString(token []byte) (string, error) {
	var value string
	err := json.Unmarshal(token, &value)
	return value, err
}

// scrubMemberValue scrubs an object member's string value. The value is
// scrubbed on its own first; when that finds nothing, it is scrubbed as the
// assignment key=value, so secrets.Scrub sees a sensitive key (password,
// token, authorization, ...) next to its value.
func scrubMemberValue(key, value string) string {
	if safe := secrets.Scrub(value); safe != value {
		return safe
	}
	assignment := key + "=" + value
	safeAssignment := secrets.Scrub(assignment)
	if safeAssignment == assignment {
		return value
	}
	if safe, ok := strings.CutPrefix(safeAssignment, key+"="); ok {
		return safe
	}
	return redactedMemberValue
}
