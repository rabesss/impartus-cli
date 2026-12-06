package server

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/rabesss/impartus-cli/internal/client"
	"github.com/rabesss/impartus-cli/internal/config"
	"github.com/rabesss/impartus-cli/internal/downloader"
)

func TestSanitizeUpstreamErr(t *testing.T) {
	tests := []struct {
		name          string
		err           error
		want          string
		secretMarkers []string
	}{
		{"nil", nil, "", nil},
		{"canceled", context.Canceled, "job was canceled or timed out", nil},
		{"no media outputs", downloader.ErrNoMediaOutputs, "no media outputs available for selected lectures", nil},
		{"deadline", context.DeadlineExceeded, "job was canceled or timed out", nil},
		{"dns", &net.DNSError{Err: "no such host"}, "upstream connection failed", nil},
		{"http status", fmt.Errorf("request failed with status 503"), "upstream API returned HTTP 503", nil},
		{"untyped http 401 remains status", fmt.Errorf("request failed with status 401"), "upstream API returned HTTP 401", nil},
		{
			"typed authentication",
			&client.AuthenticationError{Operation: "login", StatusCode: 401},
			"upstream authentication failed",
			nil,
		},
		{
			"wrapped typed authentication",
			fmt.Errorf("request failed with response-marker-secret: %w", &client.AuthenticationError{Operation: "subjects", StatusCode: 401}),
			"upstream authentication failed",
			[]string{"response-marker-secret"},
		},
		{
			"joined typed authentication",
			errors.Join(errors.New("joined-body-secret"), &client.AuthenticationError{Operation: "playlist", StatusCode: 401}),
			"upstream authentication failed",
			[]string{"joined-body-secret"},
		},
		{"auth scrubs token value", fmt.Errorf("invalid token abc123secret"), "upstream authentication failed", []string{"abc123secret"}},
		{"generic", errors.New("something broke"), "upstream API error", nil},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := sanitizeUpstreamErr(tt.err)
			if got != tt.want {
				t.Errorf("sanitizeUpstreamErr(%v) = %q, want %q", tt.err, got, tt.want)
			}
			for _, marker := range tt.secretMarkers {
				if strings.Contains(got, marker) {
					t.Errorf("sanitized message leaked sensitive data %q: %q", marker, got)
				}
			}
		})
	}
}

func TestSanitizeUpstreamErrPreservesAggregatedChunkAuthenticationFailure(t *testing.T) {
	const (
		bodyMarker = "aggregated-chunk-response-secret"
		urlMarker  = "aggregated-chunk-url-secret"
	)
	keyResponse := append([]byte{0, 0}, []byte("fedcba9876543210")...)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/key" {
			if _, err := w.Write(keyResponse); err != nil {
				t.Errorf("write key response: %v", err)
			}
			return
		}
		http.Error(w, bodyMarker, http.StatusUnauthorized)
	}))
	defer upstream.Close()

	cfg := &config.Config{
		BaseURL:                   upstream.URL,
		Token:                     "request-token",
		TempDirLocation:           t.TempDir(),
		Views:                     "left",
		EnablePipeline:            true,
		DownloadWorkersPerLecture: 1,
		DecryptWorkersPerLecture:  1,
		RateLimit:                 100,
		APIRateLimit:              100,
	}
	d := downloader.NewWithDiagnosticWriter(cfg, client.New(upstream.Client(), nil), io.Discard)
	_, err := d.DownloadPlaylist(t.Context(), client.ParsedPlaylist{
		ID:            42,
		SeqNo:         1,
		KeyURL:        upstream.URL + "/key",
		FirstViewURLs: []string{upstream.URL + "/chunk?access_token=" + urlMarker},
	}, nil, nil)
	if !errors.Is(err, client.ErrAuthentication) {
		t.Fatalf("DownloadPlaylist error = %v, want ErrAuthentication", err)
	}
	if got := sanitizeUpstreamErr(err); got != "upstream authentication failed" {
		t.Fatalf("sanitizeUpstreamErr(aggregated chunk 401) = %q", got)
	}
	if strings.Contains(err.Error(), bodyMarker) || strings.Contains(err.Error(), urlMarker) {
		t.Fatalf("aggregated chunk authentication error leaked upstream marker: %v", err)
	}
}

func TestSanitizeUpstreamErrExplainsUnconfiguredOriginRefusal(t *testing.T) {
	const urlMarker = "unconfigured-chunk-path-marker"
	keyResponse := append([]byte{0, 0}, []byte("fedcba9876543210")...)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/key" {
			if _, err := w.Write(keyResponse); err != nil {
				t.Errorf("write key response: %v", err)
			}
			return
		}
		http.Error(w, "cdn refusal", http.StatusUnauthorized)
	}))
	defer upstream.Close()

	// The upstream is outside mediaOrigins, so its chunks are sent without the
	// login and their 401 must not ask the user to sign in again.
	cfg := &config.Config{
		Token:                     "request-token",
		TempDirLocation:           t.TempDir(),
		Views:                     "left",
		EnablePipeline:            true,
		DownloadWorkersPerLecture: 1,
		DecryptWorkersPerLecture:  1,
		RateLimit:                 100,
		APIRateLimit:              100,
	}
	d := downloader.NewWithDiagnosticWriter(cfg, client.New(upstream.Client(), nil), io.Discard)
	_, err := d.DownloadPlaylist(t.Context(), client.ParsedPlaylist{
		ID:            42,
		SeqNo:         1,
		KeyURL:        upstream.URL + "/key",
		FirstViewURLs: []string{upstream.URL + "/" + urlMarker},
	}, nil, nil)
	got := sanitizeUpstreamErr(err)
	for _, want := range []string{upstream.URL, "IMPARTUS_MEDIA_ORIGINS", "without the login"} {
		if !strings.Contains(got, want) {
			t.Fatalf("sanitizeUpstreamErr(unconfigured origin 401) = %q, want it to mention %q", got, want)
		}
	}
	if strings.Contains(got, urlMarker) || strings.Contains(got, "authentication failed") {
		t.Fatalf("sanitizeUpstreamErr(unconfigured origin 401) = %q, want only the origin and no authentication failure", got)
	}
}

type timeoutErr struct{}

func (timeoutErr) Error() string   { return "i/o timeout" }
func (timeoutErr) Timeout() bool   { return true }
func (timeoutErr) Temporary() bool { return true }

func TestSanitizeUpstreamErrNetworkTimeout(t *testing.T) {
	err := &net.OpError{Op: "dial", Err: timeoutErr{}}
	if got := sanitizeUpstreamErr(err); got != "upstream connection failed" {
		t.Errorf("sanitizeUpstreamErr(timeout) = %q, want %q", got, "upstream connection failed")
	}
}

func TestSanitizeUpstreamErrPreservesClientSanitizedNetworkMetadata(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name          string
		failure       error
		assertNetwork func(*testing.T, error)
	}{
		{
			name:    "timeout",
			failure: &net.OpError{Op: "dial", Net: "tcp", Err: timeoutErr{}},
			assertNetwork: func(t *testing.T, err error) {
				var networkErr net.Error
				if !errors.As(err, &networkErr) || !networkErr.Timeout() {
					t.Fatalf("sanitized error = %v, want timeout net.Error", err)
				}
			},
		},
		{
			name: "dns",
			failure: &net.OpError{
				Op:  "dial",
				Net: "tcp",
				Err: &net.DNSError{Err: "no such host", Name: "token=dns-secret.example"},
			},
			assertNetwork: func(t *testing.T, err error) {
				var dnsErr *net.DNSError
				if !errors.As(err, &dnsErr) {
					t.Fatalf("sanitized error = %v, want DNS metadata", err)
				}
				if dnsErr.Name != "" || dnsErr.Server != "" || dnsErr.Err != "upstream DNS failure" {
					t.Fatalf("sanitized DNS metadata = %#v, want fixed fields", dnsErr)
				}
			},
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			apiClient := client.New(&http.Client{Transport: networkFailureRoundTripFunc(func(*http.Request) (*http.Response, error) {
				return nil, test.failure
			})}, nil)
			response, err := apiClient.GetAuthorizedWithToken(t.Context(), "https://api.example.test/subjects", "request-token")
			if response != nil {
				if closeErr := response.Body.Close(); closeErr != nil {
					t.Errorf("close response body: %v", closeErr)
				}
			}
			if err == nil {
				t.Fatal("GetAuthorizedWithToken() error = nil, want network failure")
			}
			if got := sanitizeUpstreamErr(err); got != "upstream connection failed" {
				t.Fatalf("sanitizeUpstreamErr() = %q, want upstream connection failed", got)
			}
			test.assertNetwork(t, err)
			if strings.Contains(err.Error(), "dns-secret.example") {
				t.Fatalf("sanitized network error exposed DNS name: %v", err)
			}
		})
	}
}

type networkFailureRoundTripFunc func(*http.Request) (*http.Response, error)

func (fn networkFailureRoundTripFunc) RoundTrip(request *http.Request) (*http.Response, error) {
	return fn(request)
}

func TestContainsAny(t *testing.T) {
	if !containsAny("Has TOKEN here", []string{"token"}) {
		t.Error("expected case-insensitive substring match")
	}
	if containsAny("clean message", []string{"token", "auth"}) {
		t.Error("expected no match for clean message")
	}
}

func TestSanitizeUpstreamErrDoesNotReportMediaOriginPolicyAsAuthentication(t *testing.T) {
	err := fmt.Errorf("chunk 0 request refused by the media origin policy: %w", client.ErrMediaOrigin)
	if got := sanitizeUpstreamErr(err); got != mediaOriginPolicyRefusal {
		t.Fatalf("sanitizeUpstreamErr() = %q, want %q", got, mediaOriginPolicyRefusal)
	}
	withheld := fmt.Errorf("chunk 0 request refused: %w", &client.UnconfiguredMediaOriginError{Strict: true})
	got := sanitizeUpstreamErr(withheld)
	if strings.Contains(got, "authentication failed") || !strings.Contains(got, "withheld") {
		t.Fatalf("sanitizeUpstreamErr() = %q, want the withheld strict refusal", got)
	}
}

func TestSanitizeUpstreamErrExplainsStrictOriginRefusal(t *testing.T) {
	const urlMarker = "strict-chunk-path-marker"
	keyResponse := append([]byte{0, 0}, []byte("fedcba9876543210")...)
	configured := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/key" {
			if _, err := w.Write(keyResponse); err != nil {
				t.Errorf("write key response: %v", err)
			}
			return
		}
		http.NotFound(w, r)
	}))
	defer configured.Close()
	var cdnRequests atomic.Int32
	cdn := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		cdnRequests.Add(1)
		w.WriteHeader(http.StatusOK)
	}))
	defer cdn.Close()

	cfg := &config.Config{
		BaseURL:                   configured.URL,
		Token:                     "request-token",
		StrictMediaOrigins:        true,
		TempDirLocation:           t.TempDir(),
		Views:                     "left",
		EnablePipeline:            true,
		DownloadWorkersPerLecture: 1,
		DecryptWorkersPerLecture:  1,
		RateLimit:                 100,
		APIRateLimit:              100,
	}
	d := downloader.NewWithDiagnosticWriter(cfg, client.New(configured.Client(), nil), io.Discard)
	_, err := d.DownloadPlaylist(t.Context(), client.ParsedPlaylist{
		ID:            42,
		SeqNo:         1,
		KeyURL:        configured.URL + "/key",
		FirstViewURLs: []string{cdn.URL + "/" + urlMarker + "?sig=strict-query-marker"},
	}, nil, nil)
	got := sanitizeUpstreamErr(err)
	for _, want := range []string{cdn.URL, "IMPARTUS_MEDIA_ORIGINS", "strictMediaOrigins"} {
		if !strings.Contains(got, want) {
			t.Fatalf("sanitizeUpstreamErr(strict refusal) = %q, want it to mention %q", got, want)
		}
	}
	for _, leaked := range []string{urlMarker, "strict-query-marker", "authentication failed"} {
		if strings.Contains(got, leaked) {
			t.Fatalf("sanitizeUpstreamErr(strict refusal) = %q, must not contain %q", got, leaked)
		}
	}
	if got := cdnRequests.Load(); got != 0 {
		t.Fatalf("unconfigured CDN requests = %d, want 0", got)
	}
}
