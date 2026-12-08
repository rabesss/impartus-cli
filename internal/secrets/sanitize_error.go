package secrets

import (
	"net"
	"reflect"
	"sort"
)

// SanitizeErrorWithToken scrubs an error chain and then removes every known
// representation of token from its presentation. If token material was found,
// the returned error is intentionally opaque and does not unwrap to the leak.
func SanitizeErrorWithToken(err error, token string) error {
	if err == nil {
		return nil
	}
	sanitized := SanitizeError(err)
	if sanitized == nil {
		return nil
	}
	redacted := RedactWithToken(sanitized.Error(), token)
	safe, ok := sanitized.(*sanitizedError)
	if !ok {
		return &sanitizedError{message: redacted}
	}
	return newSanitizedError(redacted, safe.classifications(), safe.network)
}

// SanitizeErrorWithCredentials scrubs an error chain after removing every
// known representation of the caller-provided credentials, for example a
// submitted username and password that a broken upstream echoed back. The
// values are removed before the generic scrub so a partial assignment match
// inside one of them cannot split it and leave a fragment visible.
func SanitizeErrorWithCredentials(err error, credentials ...string) error {
	if err == nil {
		return nil
	}
	ordered := append([]string(nil), credentials...)
	// Remove longer values first so a shorter credential that is a substring of
	// a longer one cannot leave the rest of the longer value behind.
	sort.SliceStable(ordered, func(left, right int) bool {
		return len(ordered[left]) > len(ordered[right])
	})
	message := safeErrorMessage(err)
	for _, credential := range ordered {
		message = replaceTokenVariants(message, credential)
	}
	collector := classificationCollector{}
	collector.collect(err, 0)
	return newSanitizedError(Scrub(message), collector.classifications, collector.network)
}

// SanitizeError scrubs sensitive URL data from HTTP errors. It always returns
// an opaque error boundary: arbitrary wrappers can expose secrets through
// Unwrap or a custom As method even when their top-level Error string is clean.
// The returned value keeps exact identity for bounded, comparable error
// classifications without exposing any raw error in its chain. Callers must
// rely on Error and errors.Is; only fixed network metadata is available via
// the narrowly controlled errors.As implementation.
func SanitizeError(err error) error {
	if err == nil {
		return nil
	}
	collector := classificationCollector{}
	collector.collect(err, 0)
	return newSanitizedError(Scrub(safeErrorMessage(err)), collector.classifications, collector.network)
}

func safeErrorMessage(err error) (message string) {
	if err == nil {
		return ""
	}
	completed := false
	func() {
		defer swallowPanic()
		message = err.Error()
		completed = true
	}()
	if !completed {
		return panicSafeErrorMessage
	}
	return message
}

const maxSanitizeErrorDepth = 64

const (
	// Error chains are application-controlled input. Keep both recursion and
	// total work bounded, including errors.Join trees and private metadata
	// slices returned by trusted in-package wrappers.
	maxSanitizeErrorNodes       = 256
	maxSanitizeErrorChildren    = 64
	maxSanitizeErrorClassifiers = 64
	panicSafeErrorMessage       = "upstream error"
)

type classificationCollector struct {
	classifications []error
	network         networkMetadata
	nodes           int
}

func (collector *classificationCollector) collect(err error, depth int) {
	if err == nil || depth >= maxSanitizeErrorDepth || collector.nodes >= maxSanitizeErrorNodes {
		return
	}
	collector.nodes++
	if safe, ok := err.(interface{ classifications() []error }); ok {
		for _, classification := range boundedClassifications(safe) {
			collector.addClassification(classification)
		}
	}
	collector.addClassification(err)
	collector.network.observe(err)
	if multi, ok := err.(interface{ Unwrap() []error }); ok {
		for _, child := range boundedUnwrapErrors(multi) {
			collector.collect(child, depth+1)
		}
		return
	}
	if single, ok := err.(interface{ Unwrap() error }); ok {
		collector.collect(safeUnwrapError(single), depth+1)
	}
}

func boundedClassifications(source interface{ classifications() []error }) []error {
	var classifications []error
	completed := false
	func() {
		defer swallowPanic()
		classifications = source.classifications()
		completed = true
	}()
	if !completed || len(classifications) == 0 {
		return nil
	}
	if len(classifications) > maxSanitizeErrorClassifiers {
		classifications = classifications[:maxSanitizeErrorClassifiers]
	}
	return classifications
}

func boundedUnwrapErrors(source interface{ Unwrap() []error }) []error {
	var children []error
	completed := false
	func() {
		defer swallowPanic()
		children = source.Unwrap()
		completed = true
	}()
	if !completed || len(children) == 0 {
		return nil
	}
	if len(children) > maxSanitizeErrorChildren {
		children = children[:maxSanitizeErrorChildren]
	}
	return children
}

func safeUnwrapError(source interface{ Unwrap() error }) (child error) {
	defer swallowPanic()
	return source.Unwrap()
}

func (collector *classificationCollector) addClassification(candidate error) {
	if !isSafeClassification(candidate) {
		return
	}
	for _, existing := range collector.classifications {
		if sameClassification(existing, candidate) {
			return
		}
	}
	if len(collector.classifications) < maxSanitizeErrorDepth*2 {
		collector.classifications = append(collector.classifications, candidate)
	}
}

func isSafeClassification(err error) bool {
	value := reflect.ValueOf(err)
	if !value.IsValid() {
		return false
	}
	if value.Kind() == reflect.Pointer {
		return !value.IsNil()
	}
	return value.Type().Comparable()
}

// sameClassification compares only exact identities/values while containing
// the one remaining panic surface in interface equality: a struct can report
// Comparable when one of its interface fields holds a slice or map.
func sameClassification(left, right error) (equal bool) {
	if !isSafeClassification(left) || !isSafeClassification(right) {
		return false
	}
	defer func() {
		if recover() != nil {
			equal = false
		}
	}()
	return left == right
}

type networkMetadata struct {
	hasNetwork bool
	dns        bool
	timeout    bool
}

func (metadata *networkMetadata) observe(err error) {
	if safe, ok := err.(interface{ networkMetadata() networkMetadata }); ok {
		metadata.merge(safeNetworkMetadata(safe))
	}
	if dnsErr, ok := err.(*net.DNSError); ok && dnsErr != nil {
		metadata.hasNetwork = true
		metadata.dns = true
		metadata.timeout = metadata.timeout || dnsErr.IsTimeout
	}
	if netErr, ok := err.(net.Error); ok && !isNilInterface(netErr) {
		metadata.hasNetwork = true
		metadata.timeout = metadata.timeout || safeTimeout(netErr)
	}
}

func isNilInterface(value any) bool {
	reflected := reflect.ValueOf(value)
	if !reflected.IsValid() {
		return true
	}
	switch reflected.Kind() {
	case reflect.Chan, reflect.Func, reflect.Interface, reflect.Map, reflect.Pointer, reflect.Slice, reflect.UnsafePointer:
		return reflected.IsNil()
	case reflect.Invalid, reflect.Bool, reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64,
		reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64, reflect.Uintptr,
		reflect.Float32, reflect.Float64, reflect.Complex64, reflect.Complex128, reflect.Array, reflect.String,
		reflect.Struct:
		return false
	}
	return false
}

func safeNetworkMetadata(source interface{ networkMetadata() networkMetadata }) (metadata networkMetadata) {
	defer swallowPanic()
	return source.networkMetadata()
}

func safeTimeout(source net.Error) (timeout bool) {
	defer swallowPanic()
	return source.Timeout()
}

func swallowPanic() {
	if recover() == nil {
		return
	}
	// Hostile error implementations are treated as opaque. The recovered
	// value is intentionally discarded and never enters a diagnostic.
}

func (metadata *networkMetadata) merge(other networkMetadata) {
	metadata.hasNetwork = metadata.hasNetwork || other.hasNetwork
	metadata.dns = metadata.dns || other.dns
	metadata.timeout = metadata.timeout || other.timeout
}

// sanitizedError deliberately does not expose Unwrap. Its classification
// references are private and are compared by exact identity only; a caller
// cannot recover hidden credentials through chain traversal or arbitrary As.
type sanitizedError struct {
	message        string
	classification []error
	network        networkMetadata
}

func newSanitizedError(message string, classifications []error, network networkMetadata) *sanitizedError {
	return &sanitizedError{
		message:        message,
		classification: append([]error(nil), classifications...),
		network:        network,
	}
}

func (err *sanitizedError) Error() string { return err.message }

func (err *sanitizedError) Is(target error) bool {
	if !isSafeClassification(target) {
		return false
	}
	for _, candidate := range err.classification {
		// Do not invoke target.Is: custom classifiers may inspect or expose
		// credential-bearing state. sameClassification contains the interface
		// equality panic for comparable structs with an uncomparable dynamic
		// interface field.
		if sameClassification(candidate, target) {
			return true
		}
	}
	return false
}

// As exposes only fixed network metadata needed by the server's error
// classifier. It never forwards the source error or invokes a source As
// method, so credentials and arbitrary concrete error values remain hidden.
func (err *sanitizedError) As(target any) bool {
	switch destination := target.(type) {
	case **net.DNSError:
		if !err.network.dns {
			return false
		}
		*destination = &net.DNSError{
			Err:       "upstream DNS failure",
			IsTimeout: err.network.timeout,
		}
		return true
	case *net.Error:
		if !err.network.hasNetwork {
			return false
		}
		*destination = sanitizedNetworkError{
			timeout: err.network.timeout,
		}
		return true
	default:
		return false
	}
}

func (err *sanitizedError) networkMetadata() networkMetadata {
	return err.network
}

type sanitizedNetworkError struct {
	timeout bool
}

func (err sanitizedNetworkError) Error() string   { return "upstream connection failed" }
func (err sanitizedNetworkError) Timeout() bool   { return err.timeout }
func (err sanitizedNetworkError) Temporary() bool { return false }

func (err *sanitizedError) classifications() []error {
	return append([]error(nil), err.classification...)
}
