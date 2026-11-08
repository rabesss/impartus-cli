package server

import (
	"context"
	"errors"
	"fmt"
	"net"
	"regexp"
	"strings"

	"github.com/rabesss/impartus-cli/internal/client"
	"github.com/rabesss/impartus-cli/internal/downloader"
)

var httpStatusRe = regexp.MustCompile(`status (\d{3})`)

// sanitizeUpstreamErr returns a generic sanitized message for upstream errors
// that may contain sensitive data (e.g., auth tokens in upstream API responses).
func sanitizeUpstreamErr(err error) string {
	if err == nil {
		return ""
	}
	// Context cancellation/timeout
	if errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
		return "job was canceled or timed out"
	}
	if errors.Is(err, downloader.ErrNoMediaOutputs) {
		return downloader.ErrNoMediaOutputs.Error()
	}
	if errors.Is(err, client.ErrNoStreams) {
		// Fixed text: no lecture listed a usable stream.
		return client.ErrNoStreams.Error()
	}
	var qualityErr *client.QualityUnavailableError
	if errors.As(err, &qualityErr) {
		return qualityErr.Error()
	}
	// DNS errors
	var dnsErr *net.DNSError
	if errors.As(err, &dnsErr) {
		return "upstream connection failed"
	}
	// Network timeout errors
	var netErr net.Error
	if errors.As(err, &netErr) && netErr.Timeout() {
		return "upstream connection failed"
	}
	// A refusal by a media origin outside mediaOrigins is reported with its
	// origin only, so the user is not asked to sign in again for nothing.
	var originErr *client.UnconfiguredMediaOriginError
	if errors.As(err, &originErr) && !errors.Is(err, client.ErrAuthentication) {
		return originErr.Error()
	}
	if errors.Is(err, client.ErrAuthentication) {
		return "upstream authentication failed"
	}
	// Any other media-origin policy refusal is not a login failure either,
	// although ErrMediaOrigin's text mentions authorization.
	if errors.Is(err, client.ErrMediaOrigin) {
		return mediaOriginPolicyRefusal
	}
	// HTTP status code errors — extract status code from formatted error messages
	errStr := err.Error()
	if match := httpStatusRe.FindStringSubmatch(errStr); len(match) > 1 {
		return fmt.Sprintf("upstream API returned HTTP %s", match[1])
	}
	// Auth errors
	if containsAny(errStr, []string{"login", "authenticate", "token", "unauthorized", "forbidden", "auth"}) {
		return "upstream authentication failed"
	}
	return "upstream API error"
}

// mediaOriginPolicyRefusal is the job error for a media URL rejected by the
// media origin policy, without the URL, which may carry signing material.
const mediaOriginPolicyRefusal = "media URL rejected by the media URL policy (check mediaOrigins / IMPARTUS_MEDIA_ORIGINS and that the URL is HTTPS without credentials)"

func containsAny(s string, substrs []string) bool {
	for _, sub := range substrs {
		if strings.Contains(strings.ToLower(s), sub) {
			return true
		}
	}
	return false
}
