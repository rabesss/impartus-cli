package server

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"

	"github.com/rabesss/impartus-cli/internal/client"
	"github.com/rabesss/impartus-cli/internal/config"
	"github.com/rabesss/impartus-cli/internal/secrets"
)

// sanitizeFilename strips path separators and applies filepath.Base to prevent
// path traversal when interpolating untrusted values (e.g. lecture.Topic) into filenames.
func sanitizeFilename(s string) string {
	s = strings.ReplaceAll(s, string(filepath.Separator), "_")
	s = strings.ReplaceAll(s, "/", "_")
	return filepath.Base(s)
}

// maxSlideSize caps a single generated slide PDF at 100 MiB. The streaming
// check remains necessary when upstream omits or misstates Content-Length.
const maxSlideSize int64 = 100 * 1024 * 1024

var errSlideSizeLimit = errors.New("slide exceeds size limit")

const maxSlideErrorBodySize int64 = 512

const slideErrorBodyOmitted = client.UpstreamErrorBodyOmitted

func readSanitizedSlideErrorBody(body io.Reader, token string) (string, error) {
	return client.ReadSanitizedErrorBody(body, maxSlideErrorBodySize, token)
}

func downloadLectureSlide(ctx context.Context, c *client.Client, cfg *config.Config, lecture client.Lecture) error {
	return downloadLectureSlideWithLimit(ctx, c, cfg, lecture, maxSlideSize)
}

func downloadLectureSlideWithLimit(ctx context.Context, c *client.Client, cfg *config.Config, lecture client.Lecture, limit int64) error {
	// G301: 0755 is standard for user download directories
	// #nosec G301
	if err := os.MkdirAll(cfg.DownloadLocation, 0o755); err != nil {
		return err
	}

	url, err := client.BaseURLPath(cfg.BaseURL, fmt.Sprintf("videos/%d/auto-generated-pdf", lecture.VideoID))
	if err != nil {
		return err
	}
	origins := append([]string{cfg.BaseURL}, cfg.MediaOrigins...)
	resp, err := c.GetAuthorizedWithMediaPolicy(ctx, url, cfg.Token, client.MediaRequestPolicy{Origins: origins, Strict: cfg.StrictMediaOrigins})
	if err != nil {
		return err
	}
	bodyClosed := false
	defer func() {
		if !bodyClosed {
			_ = resp.Body.Close() //nolint:errcheck // explicit Close checks the error on the happy path
		}
	}()

	if resp.StatusCode != http.StatusOK {
		return slideResponseError(resp, lecture.SeqNo, cfg.Token)
	}
	if resp.ContentLength > limit {
		return fmt.Errorf("slide download exceeds max size %d bytes: %w", limit, errSlideSizeLimit)
	}

	filePath := filepath.Join(cfg.DownloadLocation, fmt.Sprintf("LEC %03d %s.pdf", lecture.SeqNo, sanitizeFilename(lecture.Topic)))
	// G304: file paths are constructed from validated config and internal data.
	// #nosec G304
	f, err := os.CreateTemp(cfg.DownloadLocation, ".slide-*.part")
	if err != nil {
		return err
	}
	partPath := f.Name()
	removePart := true
	defer func() {
		_ = f.Close() //nolint:errcheck // explicit Close checks the error on the happy path
		if removePart {
			_ = os.Remove(partPath) //nolint:errcheck // best-effort cleanup on failure
		}
	}()

	written, copyErr := io.Copy(f, io.LimitReader(resp.Body, limit+1))
	if copyErr != nil {
		return fmt.Errorf("write slide download: %w", secrets.SanitizeErrorWithToken(copyErr, cfg.Token))
	}
	if written > limit {
		return fmt.Errorf("slide download exceeds max size %d bytes: %w", limit, errSlideSizeLimit)
	}
	if closeErr := f.Close(); closeErr != nil {
		return fmt.Errorf("close slide download: %w", closeErr)
	}
	if closeErr := resp.Body.Close(); closeErr != nil {
		return fmt.Errorf("close slide response: %w", secrets.SanitizeErrorWithToken(closeErr, cfg.Token))
	}
	bodyClosed = true
	if finalizeErr := finalizeSlideDownload(partPath, filePath); finalizeErr != nil {
		return finalizeErr
	}
	removePart = false
	return nil
}

func slideResponseError(resp *http.Response, sequence int, token string) error {
	if resp.StatusCode == http.StatusUnauthorized {
		return fmt.Errorf("slide download failed with status %d: %w", resp.StatusCode, &client.AuthenticationError{
			Operation:  "slide download",
			StatusCode: resp.StatusCode,
		})
	}
	body, readErr := readSanitizedSlideErrorBody(resp.Body, token)
	if readErr != nil {
		return fmt.Errorf("slide download failed for lecture %d with status %d and unreadable body: %w", sequence, resp.StatusCode, readErr)
	}
	return fmt.Errorf("slide download failed for lecture %d with status %d: %s", sequence, resp.StatusCode, body)
}

func finalizeSlideDownload(partPath, filePath string) error {
	mode := os.FileMode(0o644)
	info, err := os.Stat(filePath)
	if err == nil {
		mode = info.Mode().Perm()
	} else if !errors.Is(err, os.ErrNotExist) {
		return fmt.Errorf("inspect existing slide download: %w", err)
	}
	if err := os.Chmod(partPath, mode); err != nil {
		return fmt.Errorf("set slide download permissions: %w", err)
	}
	if err := os.Rename(partPath, filePath); err != nil {
		return fmt.Errorf("finalize slide download: %w", err)
	}
	return nil
}
