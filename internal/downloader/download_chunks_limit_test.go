package downloader

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/rabesss/impartus-cli/internal/client"
	"github.com/rabesss/impartus-cli/internal/config"
)

func TestCopyWithLimit(t *testing.T) {
	t.Run("exact limit", func(t *testing.T) {
		var dst bytes.Buffer
		written, err := copyWithLimit(&dst, bytes.NewBufferString("12345678"), 8)
		if err != nil || written != 8 || dst.String() != "12345678" {
			t.Fatalf("copyWithLimit() = (%d, %v, %q), want exact success", written, err, dst.String())
		}
	})

	t.Run("one byte over limit", func(t *testing.T) {
		var dst bytes.Buffer
		written, err := copyWithLimit(&dst, bytes.NewBufferString("123456789"), 8)
		if !errors.Is(err, errDownloadSizeLimit) || written != 9 {
			t.Fatalf("copyWithLimit() = (%d, %v), want size-limit error after 9 bytes", written, err)
		}
	})
}

func TestDownloadURLWithLimit(t *testing.T) {
	tests := []struct {
		name    string
		handler http.HandlerFunc
		wantErr bool
	}{
		{
			name: "exact limit succeeds",
			handler: func(w http.ResponseWriter, _ *http.Request) {
				_, _ = io.WriteString(w, "12345678") //nolint:errcheck // test server response write; client may abort oversized body
			},
		},
		{
			name: "declared oversize is rejected",
			handler: func(w http.ResponseWriter, _ *http.Request) {
				w.Header().Set("Content-Length", "9")
				_, _ = io.WriteString(w, "123456789") //nolint:errcheck // test server response write; client may abort oversized body
			},
			wantErr: true,
		},
		{
			name: "chunked oversize is rejected",
			handler: func(w http.ResponseWriter, _ *http.Request) {
				flusher, ok := w.(http.Flusher)
				if !ok {
					http.Error(w, "streaming unsupported", http.StatusInternalServerError)
					return
				}
				flusher.Flush()
				_, _ = io.WriteString(w, "123456789") //nolint:errcheck // test server response write; client may abort oversized body
			},
			wantErr: true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			server := httptest.NewServer(tt.handler)
			defer server.Close()
			tempDir := t.TempDir()
			d := testLimitDownloader(tempDir, client.New(server.Client(), nil))

			path, _, _, err := d.doDownloadChunkWithLimit(context.Background(), server.URL+"/chunk.ts", 1, 0, "left", false, 8)
			if tt.wantErr {
				if !errors.Is(err, errDownloadSizeLimit) {
					t.Fatalf("doDownloadChunkWithLimit() error = %v, want size-limit error", err)
				}
				assertNoChunkPartial(t, tempDir)
				return
			}
			if err != nil {
				t.Fatalf("doDownloadChunkWithLimit() unexpected error: %v", err)
			}
			contents, readErr := os.ReadFile(path)
			if readErr != nil || string(contents) != "12345678" {
				t.Fatalf("downloaded chunk = %q, %v", contents, readErr)
			}
		})
	}
}

func TestDownloadURLWithLimitRemovesInterruptedPartial(t *testing.T) {
	tempDir := t.TempDir()
	httpClient := &http.Client{Transport: roundTripFunc(func(*http.Request) (*http.Response, error) {
		return &http.Response{
			StatusCode:    http.StatusOK,
			ContentLength: -1,
			Body:          io.NopCloser(&failingChunkReader{}),
			Header:        make(http.Header),
		}, nil
	})}
	d := testLimitDownloader(tempDir, client.New(httpClient, nil))

	path, data, written, err := d.doDownloadChunkWithLimit(context.Background(), "https://media.placeholder.test/chunk.ts", 1, 0, "left", false, 8)
	if err == nil || errors.Is(err, errDownloadSizeLimit) {
		t.Fatalf("doDownloadChunkWithLimit() error = %v, want interrupted-read error", err)
	}
	if path != "" || data != nil || written != 0 {
		t.Fatalf("failed download returned path=%q data=%v written=%d", path, data, written)
	}
	assertNoChunkPartial(t, tempDir)
}

func TestDownloadChunkReadErrorsSanitizeToken(t *testing.T) {
	const token = "chunk-read-secret"
	httpClient := &http.Client{Transport: roundTripFunc(func(req *http.Request) (*http.Response, error) {
		return &http.Response{
			StatusCode:    http.StatusOK,
			ContentLength: -1,
			Body:          io.NopCloser(tokenErrorChunkReader{token: token}),
			Header:        make(http.Header),
			Request:       req,
		}, nil
	})}
	d := testLimitDownloader(t.TempDir(), client.New(httpClient, nil))
	d.config.Token = token

	for _, toMemory := range []bool{true, false} {
		t.Run(fmt.Sprintf("toMemory=%t", toMemory), func(t *testing.T) {
			path, data, written, err := d.doDownloadChunkWithLimit(t.Context(), "https://media.example.test/chunk.ts", 1, 0, "left", toMemory, 8)
			if err == nil {
				t.Fatal("doDownloadChunkWithLimit() error = nil, want read failure")
			}
			if path != "" || data != nil || written != 0 {
				t.Fatalf("failed download returned path=%q data=%v written=%d", path, data, written)
			}
			if strings.Contains(err.Error(), token) || !strings.Contains(err.Error(), "REDACTED") {
				t.Fatalf("doDownloadChunkWithLimit() leaked token: %v", err)
			}
		})
	}
}

func TestDownloadChunkScrubsUpstreamErrorBodyAtSource(t *testing.T) {
	t.Parallel()

	const digestSecret = "digest-secret-value"
	const apiSecret = "api-secret-value"
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		http.Error(w, `auth: Digest username="alice", response="`+digestSecret+`"`+"\nX-Api-Key: "+apiSecret, http.StatusServiceUnavailable)
	}))
	defer server.Close()

	d := testLimitDownloader(t.TempDir(), client.New(server.Client(), nil))
	path, data, written, err := d.doDownloadChunkWithLimit(t.Context(), server.URL+"/chunk.ts", 1, 0, "left", true, 8)
	if err == nil {
		t.Fatal("doDownloadChunkWithLimit() error = nil")
	}
	if path != "" || data != nil || written != 0 {
		t.Fatalf("failed download returned path=%q data=%v written=%d", path, data, written)
	}
	if strings.Contains(err.Error(), digestSecret) || strings.Contains(err.Error(), apiSecret) || !strings.Contains(err.Error(), "REDACTED") {
		t.Fatalf("doDownloadChunkWithLimit() leaked upstream credential: %v", err)
	}
}

func TestDownloadChunkOmitsOversizedErrorBodyBeforeRedaction(t *testing.T) {
	t.Parallel()

	const token = "chunk-oversized-unknown-token"
	body := strings.Repeat("prefix ", 70) + "unknown=" + token + " trailing diagnostic"
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusBadGateway)
		_, _ = io.WriteString(w, body) //nolint:errcheck // test server response write; client may abort oversized body
	}))
	defer server.Close()

	d := testLimitDownloader(t.TempDir(), client.New(server.Client(), nil))
	d.config.Token = token
	path, data, written, err := d.doDownloadChunkWithLimit(t.Context(), server.URL+"/chunk.ts", 1, 0, "left", true, 8)
	if err == nil {
		t.Fatal("doDownloadChunkWithLimit() error = nil, want upstream failure")
	}
	if path != "" || data != nil || written != 0 {
		t.Fatalf("failed download returned path=%q data=%v written=%d", path, data, written)
	}
	if strings.Contains(err.Error(), "unknown=") || strings.Contains(err.Error(), token[:12]) {
		t.Fatalf("chunk error exposed an oversized body prefix: %v", err)
	}
	if !strings.Contains(err.Error(), chunkErrorBodyOmitted) {
		t.Fatalf("chunk error = %v, want bounded omission", err)
	}
}

func TestDownloadChunkRedactsTokenPrefixWithinBodyCap(t *testing.T) {
	t.Parallel()

	token := strings.Repeat("long-token-", 60)
	prefix := token[:chunkErrorBodyLimit-1]
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusBadGateway)
		_, _ = io.WriteString(w, prefix) //nolint:errcheck // test server response write; client may abort oversized body
	}))
	defer server.Close()

	d := testLimitDownloader(t.TempDir(), client.New(server.Client(), nil))
	d.config.Token = token
	path, data, written, err := d.doDownloadChunkWithLimit(t.Context(), server.URL+"/chunk.ts", 1, 0, "left", true, 8)
	if err == nil {
		t.Fatal("doDownloadChunkWithLimit() error = nil, want upstream failure")
	}
	if path != "" || data != nil || written != 0 {
		t.Fatalf("failed download returned path=%q data=%v written=%d", path, data, written)
	}
	if strings.Contains(err.Error(), token[:16]) || !strings.Contains(err.Error(), "REDACTED") {
		t.Fatalf("chunk error exposed token prefix: %v", err)
	}
}

func testLimitDownloader(tempDir string, apiClient *client.Client) *Downloader {
	return &Downloader{
		config:      &config.Config{TempDirLocation: tempDir, Token: "placeholder-token"},
		client:      apiClient,
		rateLimiter: NewRateLimiter(100.0, 50.0, false),
	}
}

func assertNoChunkPartial(t *testing.T, tempDir string) {
	t.Helper()
	matches, err := filepath.Glob(filepath.Join(tempDir, "*.temp"))
	if err != nil {
		t.Fatal(err)
	}
	if len(matches) != 0 {
		t.Fatalf("partial chunk files remain: %v", matches)
	}
}

type roundTripFunc func(*http.Request) (*http.Response, error)

func (fn roundTripFunc) RoundTrip(req *http.Request) (*http.Response, error) {
	return fn(req)
}

type failingChunkReader struct {
	read bool
}

type tokenErrorChunkReader struct {
	token string
}

func (r tokenErrorChunkReader) Read([]byte) (int, error) {
	return 0, fmt.Errorf("chunk read failed unknown=%s", r.token)
}

func (r *failingChunkReader) Read(p []byte) (int, error) {
	if r.read {
		return 0, errors.New("synthetic interruption")
	}
	r.read = true
	return copy(p, "1234"), nil
}

func TestDownloadChunkKeepsErrorBodyForLongToken(t *testing.T) {
	t.Parallel()

	const body = `{"error":"quota exceeded"}`
	token := strings.Repeat("placeholder-jwt-segment-", 38)[:900]
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusBadGateway)
		_, _ = io.WriteString(w, body) //nolint:errcheck // test server response write; client may abort oversized body
	}))
	defer server.Close()

	d := testLimitDownloader(t.TempDir(), client.New(server.Client(), nil))
	d.config.Token = token
	path, _, _, err := d.doDownloadChunkWithLimit(t.Context(), server.URL+"/chunk.ts", 1, 0, "left", true, 8)
	if path != "" {
		t.Fatalf("failed chunk returned path %q", path)
	}
	if err == nil {
		t.Fatal("doDownloadChunkWithLimit() error = nil, want upstream failure")
	}
	if !strings.Contains(err.Error(), body) {
		t.Fatalf("chunk error = %v, want the upstream body %q", err, body)
	}
}

func TestDownloadChunkOmitsEncodedPartialToken(t *testing.T) {
	t.Parallel()

	token := strings.Repeat("placeholder-jwt-segment-", 38)[:900]
	var body strings.Builder
	for i := 0; i < 40; i++ {
		fmt.Fprintf(&body, `\u%04x`, token[i])
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusBadGateway)
		_, _ = io.WriteString(w, `{"error":"`+body.String()+`"}`) //nolint:errcheck // test server response write; client may abort oversized body
	}))
	defer server.Close()

	d := testLimitDownloader(t.TempDir(), client.New(server.Client(), nil))
	d.config.Token = token
	path, _, _, err := d.doDownloadChunkWithLimit(t.Context(), server.URL+"/chunk.ts", 1, 0, "left", true, 8)
	if path != "" {
		t.Fatalf("failed chunk returned path %q", path)
	}
	if err == nil || !strings.Contains(err.Error(), chunkErrorBodyOmitted) || strings.Contains(err.Error(), `\u`) {
		t.Fatalf("chunk error = %v, want the encoded token body omitted", err)
	}
}
