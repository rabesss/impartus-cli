package secrets

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/url"
	"runtime"
	"strings"
	"syscall"
	"testing"
	"time"
)

func TestSanitizeError_RedactsCredentialFragment(t *testing.T) {
	rawURL := "https://host/%zz#token=fragment-error-secret"
	raw := &url.Error{Op: "Get", URL: rawURL, Err: errors.New("redirect to " + rawURL)}
	got := SanitizeError(raw).Error()
	if strings.Contains(got, "fragment-error-secret") {
		t.Fatalf("SanitizeError leaked fragment credential: %q", got)
	}
	if !strings.Contains(got, "REDACTED") {
		t.Fatalf("SanitizeError(%q) = %q, want redaction marker", rawURL, got)
	}
}

func TestSanitizeErrorWithTokenRedactsFullyAndDoublyEncodedMalformedCredential(t *testing.T) {
	const token = "secret+a&b=c?/"
	encodedToken := fullyPercentEncode(token)
	doubleEncodedToken := fullyPercentEncode(encodedToken)
	for _, encoded := range []string{encodedToken, doubleEncodedToken} {
		rawURL := "https://host/%zz?unknown=" + encoded + "&bad=x%zz"
		raw := &url.Error{Op: "Get", URL: rawURL, Err: errors.New("redirect to " + rawURL)}
		got := SanitizeErrorWithToken(raw, token)
		if got == nil {
			t.Fatal("SanitizeErrorWithToken() = nil, want sanitized error")
		}
		for _, secret := range []string{token, encodedToken, doubleEncodedToken} {
			if strings.Contains(got.Error(), secret) {
				t.Fatalf("SanitizeErrorWithToken(%q) leaked %q: %q", rawURL, secret, got)
			}
		}
		if !strings.Contains(got.Error(), "REDACTED") {
			t.Fatalf("SanitizeErrorWithToken(%q) = %q, want redaction marker", rawURL, got)
		}
	}
}

func TestSanitizeErrorWithTokenRedactsUnknownRedirectCredential(t *testing.T) {
	const token = "Bearer redirect-secret+a&b"
	rawURL := "https://host/callback?unknown=" + url.QueryEscape(token)
	raw := &url.Error{Op: "Get", URL: rawURL, Err: errors.New("redirect to " + rawURL)}
	got := SanitizeErrorWithToken(raw, token)
	if got == nil {
		t.Fatal("SanitizeErrorWithToken() = nil, want sanitized error")
	}
	for _, secret := range []string{token, strings.TrimPrefix(token, "Bearer "), url.QueryEscape(token)} {
		if strings.Contains(got.Error(), secret) {
			t.Fatalf("SanitizeErrorWithToken() leaked %q: %q", secret, got)
		}
	}
	if !strings.Contains(got.Error(), "REDACTED") {
		t.Fatalf("SanitizeErrorWithToken() = %q, want redaction marker", got)
	}
}

func TestSanitizeErrorWithTokenRedactsJSONEscapedCredential(t *testing.T) {
	const token = "json-token&part"
	raw := errors.New(`upstream response: {"detail":"json-token\u0026part"}`)
	got := SanitizeErrorWithToken(raw, token)
	if got == nil {
		t.Fatal("SanitizeErrorWithToken() = nil, want sanitized error")
	}
	if strings.Contains(got.Error(), token) || strings.Contains(got.Error(), `json-token\u0026part`) {
		t.Fatalf("SanitizeErrorWithToken() leaked JSON-escaped token: %q", got)
	}
	if !strings.Contains(got.Error(), "REDACTED") {
		t.Fatalf("SanitizeErrorWithToken() = %q, want redaction marker", got)
	}
}

func TestSanitizeErrorWithCredentialsRemovesLongerValueFirst(t *testing.T) {
	const username = "fixture-user"
	const password = "fixture-user-pw99"
	sentinel := errors.New("sentinel")
	raw := fmt.Errorf("upstream echoed %s: %w", password, sentinel)
	got := SanitizeErrorWithCredentials(raw, username, password)
	if strings.Contains(got.Error(), "fixture") || strings.Contains(got.Error(), "pw99") {
		t.Fatalf("SanitizeErrorWithCredentials() leaked a credential fragment: %q", got)
	}
	if !strings.Contains(got.Error(), "upstream echoed REDACTED") {
		t.Fatalf("SanitizeErrorWithCredentials() = %q, want redacted context", got)
	}
	if !errors.Is(got, sentinel) {
		t.Fatal("SanitizeErrorWithCredentials() lost the error classification")
	}
}

// TestSanitizeError_ReplacesTokenInURLError is the core regression guard: an
// error from http.Client.Do embeds the full request URL (with query token) in a
// *url.Error; it must not survive sanitization.
func TestSanitizeError_ReplacesTokenInURLError(t *testing.T) {
	const secret = "supersecret-token"
	rawURL := "https://upstream/fetchvideo?ttid=1&token=" + secret
	raw := &url.Error{Op: "Get", URL: rawURL, Err: errors.New("connection refused")}

	if got := raw.Error(); !strings.Contains(got, secret) {
		t.Fatalf("precondition failed: raw url.Error must contain the token, got %q", got)
	}
	sanitized := SanitizeError(raw)
	got := sanitized.Error()
	if strings.Contains(got, secret) {
		t.Errorf("sanitized error leaked token: %q", got)
	}
	if !strings.Contains(got, "REDACTED") {
		t.Errorf("sanitized error should mark token REDACTED, got %q", got)
	}
}

func TestSanitizeError_RedactsEncodedUnknownAssignment(t *testing.T) {
	t.Parallel()

	const secret = "encoded-error-secret"
	raw := errors.New("upstream response authorization%3A%20Bearer%20" + secret)
	got := SanitizeError(raw)
	if got == nil {
		t.Fatal("SanitizeError() = nil")
	}
	if strings.Contains(got.Error(), secret) {
		t.Fatalf("SanitizeError() leaked encoded credential: %q", got)
	}
	if !strings.Contains(got.Error(), "REDACTED") {
		t.Fatalf("SanitizeError() = %q, want redaction marker", got)
	}
}

// TestSanitizeError_NilSafe ensures the helper tolerates nil.
func TestSanitizeError_NilSafe(t *testing.T) {
	if got := SanitizeError(nil); got != nil {
		t.Errorf("SanitizeError(nil) = %v, want nil", got)
	}
	if got := ScrubError(nil); got != "" {
		t.Errorf("ScrubError(nil) = %q, want empty", got)
	}
}

// TestSanitizeError_MalformedURLErrorStillRedacts: http.NewRequest wraps a
// url.Parse failure in a *url.Error whose URL is the raw malformed tokenized
// URL. SanitizeError must scrub it, not rebuild the leak.
func TestSanitizeError_MalformedURLErrorStillRedacts(t *testing.T) {
	const secret = "parsefail-secret"
	malformed := "https://host/%zz?token=" + secret
	raw := &url.Error{Op: "Get", URL: malformed, Err: errors.New("invalid URL escape %zz")}
	if got := raw.Error(); !strings.Contains(got, secret) {
		t.Fatalf("precondition failed: raw error must contain token, got %q", got)
	}
	got := SanitizeError(raw).Error()
	if strings.Contains(got, secret) {
		t.Errorf("SanitizeError leaked token from malformed-URL error: %q", got)
	}
	if !strings.Contains(got, "REDACTED") {
		t.Errorf("SanitizeError should redact malformed-URL token, got %q", got)
	}
}

// TestSanitizeError_NonURLErrorScrubsEmbeddedURL is the defense-in-depth guard
// for arbitrary error types whose message embeds a tokenized URL. Such errors
// must not pass through unscrubbed.
func TestSanitizeError_NonURLErrorScrubsEmbeddedURL(t *testing.T) {
	const secret = "embedded-secret"
	raw := errors.New("upstream redirect to https://host/cb?token=" + secret)
	got := SanitizeError(raw).Error()
	if strings.Contains(got, secret) {
		t.Errorf("SanitizeError leaked embedded-URL token from non-url.Error: %q", got)
	}
	if !strings.Contains(got, "REDACTED") {
		t.Errorf("SanitizeError should redact embedded-URL token, got %q", got)
	}
	// Errors with no embedded URLs pass through unchanged (same string).
	plain := errors.New("connection refused")
	if SanitizeError(plain).Error() != plain.Error() {
		t.Errorf("SanitizeError should pass through clean errors unchanged")
	}
}

// TestSanitizeError_UnwrapDoesNotRecoverToken is the chain-severance guard.
// SanitizeError is a redaction boundary: a caller that walks the error chain
// via errors.Unwrap / errors.Is / errors.As must never recover the original
// secret-bearing error, even when it was wrapped with %w.
func TestSanitizeError_UnwrapDoesNotRecoverToken(t *testing.T) {
	const secret = "unwrap-secret"
	inner := errors.New("redirect to https://host/cb?token=" + secret)
	wrapped := fmt.Errorf("login failed: %w", inner) // not a *url.Error
	sanitized := SanitizeError(wrapped)

	// Walk every reachable error via Unwrap; none may carry the token.
	visited := map[error]bool{}
	for cur := sanitized; cur != nil && !visited[cur]; cur = errors.Unwrap(cur) {
		visited[cur] = true
		if strings.Contains(cur.Error(), secret) {
			t.Errorf("token recovered via error chain unwrapping: %q", cur.Error())
		}
	}

	// Same guarantee for a *url.Error whose inner Err embeds the token.
	nested := &url.Error{
		Op: "Get", URL: "https://host/p?token=" + secret,
		Err: errors.New("dial failed; see https://host/log?token=" + secret),
	}
	for cur := SanitizeError(nested); cur != nil && !visited[cur]; cur = errors.Unwrap(cur) {
		visited[cur] = true
		if strings.Contains(cur.Error(), secret) {
			t.Errorf("token recovered via url.Error chain unwrapping: %q", cur.Error())
		}
	}
}

type hiddenCause struct {
	inner error
}

func (cause hiddenCause) Error() string { return "opaque transport failure" }

func (cause hiddenCause) Unwrap() error { return cause.inner }

func TestSanitizeErrorWithTokenSeversHiddenCredentialChain(t *testing.T) {
	const secret = "hidden-chain-secret"
	classification := errors.New("safe classification")
	raw := hiddenCause{inner: fmt.Errorf("request token=%s: %w", secret, classification)}
	sanitized := SanitizeErrorWithToken(raw, secret)
	if sanitized == nil {
		t.Fatal("SanitizeErrorWithToken() = nil, want sanitized error")
	}
	if strings.Contains(sanitized.Error(), secret) {
		t.Fatalf("SanitizeErrorWithToken() leaked hidden child credential: %q", sanitized)
	}
	if errors.Unwrap(sanitized) != nil {
		t.Fatalf("SanitizeErrorWithToken() exposed hidden child through Unwrap: %v", errors.Unwrap(sanitized))
	}
	if !errors.Is(sanitized, classification) {
		t.Fatal("SanitizeErrorWithToken() lost safe error classification")
	}
	var recovered hiddenCause
	if errors.As(sanitized, &recovered) {
		t.Fatalf("SanitizeErrorWithToken() exposed hidden cause through As: %v", recovered)
	}
}

func TestSanitizeErrorWithTokenPreservesCancellationClassification(t *testing.T) {
	const token = "cancel-token"
	rawURL := "https://host/path?unknown=" + url.QueryEscape(token)
	raw := fmt.Errorf("request failed: %w", &url.Error{Op: "Get", URL: rawURL, Err: context.Canceled})
	sanitized := SanitizeErrorWithToken(raw, token)
	if sanitized == nil {
		t.Fatal("SanitizeErrorWithToken() = nil, want sanitized error")
	}
	if !errors.Is(sanitized, context.Canceled) {
		t.Fatalf("SanitizeErrorWithToken() lost context.Canceled classification: %v", sanitized)
	}
	if errors.Unwrap(sanitized) != nil {
		t.Fatalf("SanitizeErrorWithToken() exposed raw cancellation chain: %v", errors.Unwrap(sanitized))
	}
	if strings.Contains(sanitized.Error(), token) {
		t.Fatalf("SanitizeErrorWithToken() leaked token: %q", sanitized)
	}
}

func TestSanitizeErrorSeversHiddenCredentialChain(t *testing.T) {
	const secret = "hidden-sanitize-secret"
	classification := errors.New("safe classification")
	raw := hiddenCause{inner: fmt.Errorf("request token=%s: %w", secret, classification)}
	sanitized := SanitizeError(raw)
	if sanitized == nil {
		t.Fatal("SanitizeError() = nil, want sanitized error")
	}
	if strings.Contains(sanitized.Error(), secret) {
		t.Fatalf("SanitizeError() leaked hidden child credential: %q", sanitized)
	}
	if errors.Unwrap(sanitized) != nil {
		t.Fatalf("SanitizeError() exposed hidden child through Unwrap: %v", errors.Unwrap(sanitized))
	}
	if !errors.Is(sanitized, classification) {
		t.Fatal("SanitizeError() lost safe error classification")
	}
}

type customAsSecretError struct {
	secret string
}

func (cause customAsSecretError) Error() string { return "opaque transport failure" }

func (cause customAsSecretError) As(target any) bool {
	recovered, ok := target.(*customAsSecretError)
	if !ok {
		return false
	}
	*recovered = cause
	return true
}

func TestSanitizeErrorTreatsCustomAsAsOpaque(t *testing.T) {
	const secret = "custom-as-secret"
	raw := &url.Error{
		Op:  "Get",
		URL: "https://host/path?token=" + secret,
		Err: customAsSecretError{secret: secret},
	}
	sanitized := SanitizeError(raw)
	if sanitized == nil {
		t.Fatal("SanitizeError() = nil, want sanitized error")
	}
	var recovered customAsSecretError
	if errors.As(sanitized, &recovered) {
		t.Fatalf("SanitizeError() exposed custom As error: %#v", recovered)
	}
	if errors.Unwrap(sanitized) != nil {
		t.Fatalf("SanitizeError() exposed raw chain: %v", errors.Unwrap(sanitized))
	}
}

type cyclicSecretError struct{}

func (cyclicSecretError) Error() string { return "cyclic transport failure" }

func (cause *cyclicSecretError) Unwrap() error { return cause }

func TestSanitizeErrorBoundsCyclicClassificationTraversal(t *testing.T) {
	raw := &cyclicSecretError{}
	started := time.Now()
	sanitized := SanitizeErrorWithToken(raw, "cycle-token")
	if elapsed := time.Since(started); elapsed > 500*time.Millisecond {
		t.Fatalf("SanitizeErrorWithToken() took %v on cyclic error", elapsed)
	}
	if sanitized == nil || errors.Unwrap(sanitized) != nil {
		t.Fatalf("SanitizeErrorWithToken() = %v, want opaque non-unwrapping error", sanitized)
	}
	if !errors.Is(sanitized, raw) {
		t.Fatal("SanitizeErrorWithToken() lost exact cyclic classification")
	}
}

type pointerClassificationError struct {
	message string
}

func (cause *pointerClassificationError) Error() string { return cause.message }

func TestSanitizedErrorMatchesOnlyExactPointerClassification(t *testing.T) {
	first := &pointerClassificationError{message: "same classification"}
	second := &pointerClassificationError{message: "same classification"}
	sanitized := SanitizeError(first)
	if !errors.Is(sanitized, first) {
		t.Fatal("SanitizeError() lost exact pointer classification")
	}
	if errors.Is(sanitized, second) {
		t.Fatal("SanitizeError() matched a distinct pointer classification")
	}
	runtime.GC()
	if errors.Is(sanitized, second) {
		t.Fatal("SanitizeError() matched a distinct pointer after GC")
	}
}

type interfaceFieldClassification struct {
	value any
}

func (cause interfaceFieldClassification) Error() string { return "interface classification" }

func TestSanitizedErrorContainsUncomparableInterfaceClassification(t *testing.T) {
	t.Parallel()

	raw := interfaceFieldClassification{value: []byte("credential")}
	sanitized := SanitizeError(raw)
	if sanitized == nil {
		t.Fatal("SanitizeError() = nil")
	}
	defer func() {
		if recovered := recover(); recovered != nil {
			t.Fatalf("classification comparison panicked: %v", recovered)
		}
	}()
	if errors.Is(sanitized, raw) {
		t.Fatal("SanitizeError() matched an uncomparable dynamic classification")
	}
}

func TestSanitizedErrorPreservesComparableErrnoClassification(t *testing.T) {
	const first syscall.Errno = 13
	const second syscall.Errno = 14
	sanitized := SanitizeError(first)
	if !errors.Is(sanitized, first) {
		t.Fatal("SanitizeError() lost comparable errno classification")
	}
	if errors.Is(sanitized, second) {
		t.Fatal("SanitizeError() matched a distinct errno classification")
	}
}

func TestSanitizedErrorExposesOnlySafeNetworkMetadata(t *testing.T) {
	dns := &net.DNSError{Err: "no such host", Name: "token=credential.example"}
	sanitized := SanitizeError(fmt.Errorf("lookup failed: %w", dns))
	var recoveredDNS *net.DNSError
	if !errors.As(sanitized, &recoveredDNS) {
		t.Fatal("SanitizeError() did not preserve DNS classification")
	}
	if recoveredDNS.Err != "upstream DNS failure" || recoveredDNS.Name != "" || recoveredDNS.Server != "" {
		t.Fatalf("sanitized DNS metadata = %#v, want fixed fields", recoveredDNS)
	}
	var networkErr net.Error
	if !errors.As(sanitized, &networkErr) {
		t.Fatal("SanitizeError() did not preserve net.Error classification")
	}
	if networkErr.Timeout() {
		t.Fatal("non-timeout DNS error was classified as a timeout")
	}
	if strings.Contains(sanitized.Error(), "credential.example") {
		t.Fatalf("SanitizeError() exposed DNS credential marker: %v", sanitized)
	}
}

type timeoutNetworkError struct{}

func (timeoutNetworkError) Error() string { return "network timeout" }

func (timeoutNetworkError) Timeout() bool { return true }

func (timeoutNetworkError) Temporary() bool { return true }

func TestSanitizedErrorPreservesTimeoutNetworkMetadata(t *testing.T) {
	sanitized := SanitizeError(&timeoutNetworkError{})
	var networkErr net.Error
	if !errors.As(sanitized, &networkErr) || !networkErr.Timeout() {
		t.Fatalf("SanitizeError() network metadata = %#v, want timeout net.Error", sanitized)
	}
}

type panicErrorMessage struct{}

func (panicErrorMessage) Error() string { panic("hostile Error must not escape") }

type panicUnwrapError struct{}

func (panicUnwrapError) Error() string { return "panic unwrap" }

func (panicUnwrapError) Unwrap() error { panic("hostile Unwrap must not escape") }

type panicClassificationError struct{}

func (panicClassificationError) Error() string { return "panic classifications" }

func (panicClassificationError) classifications() []error {
	panic("hostile classifications must not escape")
}

type panicNetworkMetadataError struct{}

func (panicNetworkMetadataError) Error() string { return "panic metadata" }

func (panicNetworkMetadataError) networkMetadata() networkMetadata {
	panic("hostile network metadata must not escape")
}

type panicTimeoutError struct{}

func (panicTimeoutError) Error() string { return "panic timeout" }

func (panicTimeoutError) Timeout() bool { panic("hostile Timeout must not escape") }

func (panicTimeoutError) Temporary() bool { return false }

type wideUnwrapError struct {
	children []error
}

func (wideUnwrapError) Error() string { return "wide unwrap" }

func (err wideUnwrapError) Unwrap() []error { return err.children }

func TestSanitizeErrorPanicSafeAcrossHostileInterfaces(t *testing.T) {
	t.Parallel()

	for _, raw := range []error{
		panicErrorMessage{}, panicUnwrapError{}, panicClassificationError{}, panicNetworkMetadataError{}, panicTimeoutError{},
	} {
		t.Run(fmt.Sprintf("%T", raw), func(t *testing.T) {
			sanitized := SanitizeError(raw)
			if sanitized == nil {
				t.Fatal("SanitizeError() = nil")
			}
			if got := sanitized.Error(); got == "" {
				t.Fatal("SanitizeError() returned an empty safe message")
			}
			if errors.Unwrap(sanitized) != nil {
				t.Fatalf("SanitizeError() exposed a hostile chain: %v", errors.Unwrap(sanitized))
			}
		})
	}
}

func TestSanitizeErrorBoundsTotalHostileUnwrapTree(t *testing.T) {
	t.Parallel()

	children := make([]error, maxSanitizeErrorChildren*maxSanitizeErrorChildren)
	for index := range children {
		children[index] = fmt.Errorf("child-%d", index)
	}
	collector := classificationCollector{}
	collector.collect(wideUnwrapError{children: children}, 0)
	if collector.nodes > maxSanitizeErrorNodes {
		t.Fatalf("classification traversal visited %d nodes, want <= %d", collector.nodes, maxSanitizeErrorNodes)
	}
	if len(collector.classifications) > maxSanitizeErrorDepth*2 {
		t.Fatalf("classification collection kept %d values, want <= %d", len(collector.classifications), maxSanitizeErrorDepth*2)
	}
}

func TestSanitizeErrorIgnoresTypedNilNetworkErrors(t *testing.T) {
	t.Parallel()

	var dns *net.DNSError
	var timeout *panicTimeoutError
	for _, raw := range []error{dns, timeout} {
		sanitized := SanitizeError(raw)
		if sanitized == nil {
			t.Fatal("SanitizeError(typed nil) = nil")
		}
		var dnsResult *net.DNSError
		if errors.As(sanitized, &dnsResult) {
			t.Fatalf("typed nil DNS error was exposed: %#v", dnsResult)
		}
		var networkResult net.Error
		if errors.As(sanitized, &networkResult) {
			t.Fatalf("typed nil net.Error was exposed: %#v", networkResult)
		}
	}
}
