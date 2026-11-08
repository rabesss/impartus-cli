// Package downloader handles downloading, decrypting, and joining video lecture chunks.
package downloader

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/vbauerster/mpb/v8"
	"github.com/vbauerster/mpb/v8/decor"

	"github.com/rabesss/impartus-cli/internal/client"
	"github.com/rabesss/impartus-cli/internal/config"
	"github.com/rabesss/impartus-cli/internal/retry"
	"github.com/rabesss/impartus-cli/internal/secrets"
	"github.com/rabesss/impartus-cli/internal/selection"
)

var (
	// ErrNoSelectedMedia reports that one playlist has no chunks for the
	// configured camera selection. Callers may skip that lecture while retaining
	// other valid outputs in the same batch.
	ErrNoSelectedMedia = errors.New("no selected media")
	// ErrNoMediaOutputs reports that a selected batch produced no usable final
	// outputs after unavailable playlists were skipped.
	ErrNoMediaOutputs = errors.New("no media outputs available for selected lectures")
)

// DownloadedPlaylist holds the result of downloading a complete playlist.
type DownloadedPlaylist struct {
	FirstViewChunks  []string
	SecondViewChunks []string
	Playlist         client.ParsedPlaylist
}

// M3U8File represents temporary M3U8 manifest files for FFmpeg input.
type M3U8File struct {
	FirstViewFile  string
	SecondViewFile string
	Playlist       client.ParsedPlaylist
}

// JoinResult contains typed output paths from joining downloaded chunks. Each
// populated path has a matching container supplied by the code that created it.
type JoinResult struct {
	LeftOutput     string
	LeftContainer  string
	RightOutput    string
	RightContainer string
	BothOutput     string
	BothContainer  string
}

// JoinOutput describes one published media output and its stable artifact
// metadata. Outputs are ordered left, right, then both.
type JoinOutput struct {
	Path      string
	View      string
	Container string
}

// Outputs returns non-empty outputs with their view and container metadata.
func (r JoinResult) Outputs() []JoinOutput {
	outputs := make([]JoinOutput, 0, 3)
	for _, output := range []JoinOutput{
		{Path: r.LeftOutput, View: "left", Container: r.LeftContainer},
		{Path: r.RightOutput, View: "right", Container: r.RightContainer},
		{Path: r.BothOutput, View: "both", Container: r.BothContainer},
	} {
		if strings.TrimSpace(output.Path) != "" {
			outputs = append(outputs, output)
		}
	}
	return outputs
}

// OutputPaths returns the non-empty output file paths in left, right, both order.
func (r JoinResult) OutputPaths() []string {
	paths := make([]string, 0, 3)
	for _, output := range r.Outputs() {
		paths = append(paths, output.Path)
	}
	return paths
}

type viewConfig struct {
	Included func(*config.Config) bool
	Label    string
}

var (
	firstViewConfig  = viewConfig{Included: (*config.Config).IncludesLeft, Label: "left"}
	secondViewConfig = viewConfig{Included: (*config.Config).IncludesRight, Label: "right"}
)

// Downloader orchestrates chunk downloading, decryption, and FFmpeg joining.
type Downloader struct {
	config         *config.Config
	client         *client.Client
	diagnostics    *log.Logger
	rateLimiter    *RateLimiter
	retry          retry.Policy
	ffmpegPath     string
	playlistSlots  chan struct{}
	mediaOriginErr error
	mediaOrigins   []string
	// resume is set on the per-invocation copy that writes into a resumable
	// workspace; chunks it already holds are reused instead of fetched.
	resume *resumeState

	// pipelineObserver is a package-private lifecycle hook used by tests.
	pipelineObserver func(*LecturePipeline)
}

const maxDecryptionKeyResponseSize int64 = 4 * 1024

// New creates a new Downloader with the given config and API client.
func New(cfg *config.Config, apiClient *client.Client) *Downloader {
	return newDownloader(cfg, apiClient, log.Default())
}

// NewWithDiagnosticWriter creates a downloader whose operational diagnostics
// are isolated to output. A nil output disables diagnostics.
func NewWithDiagnosticWriter(cfg *config.Config, apiClient *client.Client, output io.Writer) *Downloader {
	if output == nil {
		output = io.Discard
	}
	return newDownloader(cfg, apiClient, log.New(output, "", log.LstdFlags))
}

func newDownloader(cfg *config.Config, apiClient *client.Client, diagnostics *log.Logger) *Downloader {
	if cfg == nil {
		cfg = &config.Config{}
	}
	cfg.ApplyDefaults()
	if apiClient == nil {
		apiClient = client.New(nil, nil)
	}
	origins := append([]string{cfg.BaseURL}, cfg.MediaOrigins...)
	mediaOriginErr := client.ValidateMediaOrigins(origins...)
	playlistSlots := make(chan struct{}, safeConcurrentPlaylists(cfg))
	return &Downloader{
		config:         cfg,
		client:         apiClient,
		diagnostics:    diagnostics,
		rateLimiter:    NewRateLimiterFromConfig(cfg),
		retry:          retry.Default(cfg.RetryBudgetDuration()),
		playlistSlots:  playlistSlots,
		ffmpegPath:     "ffmpeg",
		mediaOriginErr: mediaOriginErr,
		mediaOrigins:   append([]string(nil), origins...),
	}
}

// strictOriginRefusal returns the strictMediaOrigins refusal in err, if any.
// It carries only the refused scheme://host[:port], so it is safe to report.
func strictOriginRefusal(err error) *client.UnconfiguredMediaOriginError {
	var originErr *client.UnconfiguredMediaOriginError
	if errors.As(err, &originErr) && originErr.Strict {
		return originErr
	}
	return nil
}

// mediaPolicy is the request-scoped origin policy for playlist, segment and
// key requests: the API base URL plus mediaOrigins, refused before sending
// when strictMediaOrigins is set.
func (d *Downloader) mediaPolicy() client.MediaRequestPolicy {
	return client.MediaRequestPolicy{Origins: d.mediaOrigins, Strict: d.config.StrictMediaOrigins}
}

func (d *Downloader) logDiagnostic(format string, args ...any) {
	diagnostics := d.diagnostics
	if diagnostics == nil {
		diagnostics = log.Default()
	}
	diagnostics.Printf(format, args...)
}

func safeConcurrentPlaylists(cfg *config.Config) int {
	const browserObservedMediaBurst = 24
	if cfg.DownloadWorkersPerLecture <= 0 {
		return 1
	}
	limit := browserObservedMediaBurst / cfg.DownloadWorkersPerLecture
	if limit < 1 {
		limit = 1
	}
	if cfg.NumWorkers > 0 && cfg.NumWorkers < limit {
		return cfg.NumWorkers
	}
	return limit
}

func (d *Downloader) acquirePlaylistSlot(ctx context.Context) (func(), error) {
	if d.playlistSlots == nil {
		return func() {}, nil
	}
	select {
	case d.playlistSlots <- struct{}{}:
		return func() { <-d.playlistSlots }, nil
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

// FetchLecturePlaylists delegates to client.GetPlaylists.
func (d *Downloader) FetchLecturePlaylists(ctx context.Context, lectures []client.Lecture) ([]client.ParsedPlaylist, error) {
	if d.mediaOriginErr != nil {
		return nil, d.mediaOriginErr
	}
	return d.client.GetPlaylists(ctx, d.config, lectures)
}

func (d *Downloader) downloadLecturePlaylists(ctx context.Context, playlists []client.ParsedPlaylist, p *mpb.Progress, tracker *ProgressTracker) ([]DownloadedPlaylist, error) {
	results := make([]DownloadedPlaylist, 0, len(playlists))
	for _, playlist := range playlists {
		downloadedPlaylist, err := d.DownloadPlaylist(ctx, playlist, p, tracker)
		if err != nil {
			return results, err
		}
		results = append(results, downloadedPlaylist)
	}
	return results, nil
}

// DownloadPlaylist downloads all chunks for both views of a playlist.
func (d *Downloader) DownloadPlaylist(ctx context.Context, playlist client.ParsedPlaylist, p *mpb.Progress, tracker *ProgressTracker) (DownloadedPlaylist, error) {
	// An invalid media origin policy fails every request. Report it before
	// the key fetch and workspace setup, which a clear playlist would
	// otherwise skip straight past.
	if d.mediaOriginErr != nil {
		return DownloadedPlaylist{}, d.mediaOriginErr
	}
	releasePlaylistSlot, err := d.acquirePlaylistSlot(ctx)
	if err != nil {
		return DownloadedPlaylist{}, err
	}
	defer releasePlaylistSlot()

	// A playlist without a key is clear HLS: a nil key makes every chunk a
	// plain copy. fetchDecryptionKey never returns nil or a wrong-length key,
	// so an encrypted playlist cannot fall through to the clear path.
	var decryptionKey []byte
	if playlist.KeyURL != "" {
		decryptionKey, err = d.fetchDecryptionKey(ctx, playlist.KeyURL)
		if err != nil {
			return DownloadedPlaylist{}, err
		}
		defer zeroKey(decryptionKey) // zero key after all chunks are processed
	}
	if err := os.MkdirAll(d.config.TempDirLocation, 0o755); err != nil { // #nosec G301
		return DownloadedPlaylist{}, err
	}
	if d.resume != nil {
		verify := d.resume.verifyClear
		if decryptionKey != nil {
			verify = func() (bool, error) { return d.resume.verifyKey(decryptionKey) }
		}
		discarded, err := verify()
		if err != nil {
			return DownloadedPlaylist{}, fmt.Errorf("prepare resumable workspace: %w", secrets.SanitizeError(err))
		}
		if discarded {
			d.logDiagnostic("lecture %d: decryption key changed; discarding earlier chunks", playlist.ID)
		}
	}

	if d.config.EnablePipeline {
		return d.downloadPlaylistPipelined(ctx, playlist, decryptionKey, p, tracker)
	}

	downloadedPlaylist := DownloadedPlaylist{Playlist: playlist}
	var firstFailed, secondFailed int
	var firstCause, secondCause error
	downloadedPlaylist.FirstViewChunks, firstFailed, firstCause = d.downloadViewChunks(ctx, p, tracker, playlist, playlist.FirstViewURLs, firstViewConfig, decryptionKey)
	downloadedPlaylist.SecondViewChunks, secondFailed, secondCause = d.downloadViewChunks(ctx, p, tracker, playlist, playlist.SecondViewURLs, secondViewConfig, decryptionKey)
	if firstFailed > 0 || secondFailed > 0 {
		if cause := chunkFailureCause(firstCause, secondCause); cause != nil {
			return downloadedPlaylist, fmt.Errorf("%w: download incomplete: %d first-view and %d second-view chunks failed", cause, firstFailed, secondFailed)
		}
		return downloadedPlaylist, fmt.Errorf("download incomplete: %d first-view and %d second-view chunks failed", firstFailed, secondFailed)
	}
	return downloadedPlaylist, nil
}

func (d *Downloader) downloadPlaylistPipelined(ctx context.Context, playlist client.ParsedPlaylist, decryptionKey []byte, p *mpb.Progress, tracker *ProgressTracker) (DownloadedPlaylist, error) {
	totalChunks := d.totalChunksForPlaylist(playlist)
	downloadedPlaylist := DownloadedPlaylist{Playlist: playlist}
	if totalChunks == 0 {
		return downloadedPlaylist, nil
	}

	pipeline := d.newLecturePipeline(ctx, playlist, decryptionKey, tracker)
	defer pipeline.cancelPipeline()
	if d.pipelineObserver != nil {
		d.pipelineObserver(pipeline)
	}
	pipeline.Start()

	downloadBar := d.newPipelineBar(p, playlist.SeqNo, totalChunks)
	submitErrCh := make(chan error, 1)
	go func() {
		err := d.submitPipelineTasks(pipeline, playlist)
		if err != nil {
			pipeline.cancelPipeline()
		}
		pipeline.FinishSubmission(totalChunks)
		submitErrCh <- err
	}()

	monitorDone := d.monitorPipelineProgress(downloadBar, pipeline, totalChunks)
	result := pipeline.Collect()
	submitErr := <-submitErrCh

	d.stopPipelineMonitor(monitorDone, downloadBar, totalChunks)
	if err := pipelineCancellationError(ctx, result, totalChunks); err != nil {
		return downloadedPlaylist, errors.Join(err, pipelineFailureError(result.Failures))
	}
	if submitErr != nil {
		return downloadedPlaylist, submitErr
	}
	if failureErr := pipelineFailureError(result.Failures); failureErr != nil {
		return downloadedPlaylist, failureErr
	}
	downloadedPlaylist.FirstViewChunks = result.FirstViewChunks
	downloadedPlaylist.SecondViewChunks = result.SecondViewChunks
	return downloadedPlaylist, nil
}

var errPipelineIncomplete = errors.New("pipeline collection incomplete")

func pipelineCancellationError(ctx context.Context, result PipelineResult, totalChunks int) error {
	// Once every submitted chunk has a terminal result, collection is complete:
	// preserve that success or a genuine detailed chunk failure even if
	// cancellation races with finalization. Any terminal cancellation failure
	// still represents the parent's cancellation, even alongside diagnostics
	// from chunks that failed first for another reason.
	if len(result.FirstViewChunks)+len(result.SecondViewChunks)+len(result.Failures) == totalChunks {
		if ctx.Err() != nil {
			for _, failure := range result.Failures {
				if failure.Canceled {
					return ctx.Err()
				}
			}
		}
		return nil
	}
	collected := len(result.FirstViewChunks) + len(result.SecondViewChunks) + len(result.Failures)
	return errors.Join(
		ctx.Err(),
		fmt.Errorf("%w: collected %d of %d terminal chunk results", errPipelineIncomplete, collected, totalChunks),
	)
}

func pipelineFailureError(failures []ChunkFailure) error {
	if len(failures) == 0 {
		return nil
	}
	details := make([]string, 0, len(failures))
	var cause error
	for _, failure := range failures {
		details = append(details, fmt.Sprintf("%s view chunk %d: %s", failure.View, failure.ChunkID, failure.Detail))
		if failure.Authentication {
			cause = client.ErrAuthentication
		} else if failure.UnconfiguredOrigin != nil {
			cause = chunkFailureCause(cause, failure.UnconfiguredOrigin)
		}
	}
	if cause != nil {
		return fmt.Errorf("%w: %d chunks failed to download: %s", cause, len(failures), strings.Join(details, "; "))
	}
	return fmt.Errorf("%d chunks failed to download: %s", len(failures), strings.Join(details, "; "))
}

// DownloadAndJoinPlaylist downloads a playlist and joins the chunks into final output file(s).
func (d *Downloader) DownloadAndJoinPlaylist(ctx context.Context, playlist client.ParsedPlaylist, p *mpb.Progress, tracker *ProgressTracker) (JoinResult, error) {
	if err := ctx.Err(); err != nil {
		return JoinResult{}, err
	}
	if d.mediaOriginErr != nil {
		return JoinResult{}, d.mediaOriginErr
	}
	if d.totalChunksForPlaylist(playlist) == 0 {
		return JoinResult{}, fmt.Errorf("%w for lecture %d", ErrNoSelectedMedia, playlist.ID)
	}
	// Each invocation owns its workspace under the caller-owned base
	// directory: the lecture's resumable workspace, or a one-off one when
	// another download of the same lecture holds it.
	workspace, err := d.openLectureWorkspace(playlist)
	if err != nil {
		return JoinResult{}, err
	}
	succeeded := false
	defer func() { workspace.close(d, succeeded) }()

	invocationConfig := *d.config
	invocationConfig.TempDirLocation = workspace.dir
	invocationDownloader := *d
	invocationDownloader.config = &invocationConfig
	invocationDownloader.resume = workspace.resume

	downloadedPlaylist, err := invocationDownloader.DownloadPlaylist(ctx, playlist, p, tracker)
	if err != nil {
		return JoinResult{}, err
	}
	metadataFile, err := invocationDownloader.CreateTempM3U8File(downloadedPlaylist)
	if err != nil {
		return JoinResult{}, err
	}
	result, err := invocationDownloader.JoinLectureOutput(ctx, metadataFile)
	succeeded = err == nil
	return result, err
}

// DownloadAndJoin downloads one playlist without owning a presentation-layer
// progress renderer. Interactive frontends translate the returned lifecycle
// result into their own UI events.
func (d *Downloader) DownloadAndJoin(ctx context.Context, playlist client.ParsedPlaylist) (JoinResult, error) {
	return d.DownloadAndJoinPlaylist(ctx, playlist, nil, nil)
}

// DownloadAndJoinWithProgress downloads one playlist and reports progress from
// the same tracker used by the CLI downloader path.
func (d *Downloader) DownloadAndJoinWithProgress(
	ctx context.Context,
	playlist client.ParsedPlaylist,
	report func(float64),
) (JoinResult, error) {
	tracker := NewProgressTrackerWithOptions(1, d.totalChunksForPlaylist(playlist), nil, ProgressTrackerOptions{
		OnProgress: report,
	})
	defer tracker.Stop()
	result, err := d.DownloadAndJoinPlaylist(ctx, playlist, nil, tracker)
	if err == nil {
		LectureCompleted(tracker)
	}
	return result, err
}

// JoinLectureOutput joins the chunks described by the M3U8 file into final output.
func (d *Downloader) JoinLectureOutput(ctx context.Context, file M3U8File) (JoinResult, error) {
	if d.config.AudioOnly {
		return d.joinAudioOutput(ctx, file)
	}
	return d.joinVideoOutput(ctx, file)
}

// downloadViewChunks returns the downloaded chunk paths, the failure count
// and the failure cause from chunkFailureCause.
func (d *Downloader) downloadViewChunks(ctx context.Context, p *mpb.Progress, tracker *ProgressTracker, playlist client.ParsedPlaylist, urls []string, vc viewConfig, decryptionKey []byte) ([]string, int, error) {
	if len(urls) == 0 || !vc.Included(d.config) {
		return nil, 0, nil
	}
	bar := d.newViewBar(p, len(urls), playlist.SeqNo, vc.Label)
	chunks := make([]string, 0, len(urls))
	failed := 0
	var cause error
	for i, chunkURL := range urls {
		chunkPath, err := d.downloadAndDecryptChunk(ctx, chunkURL, playlist.ID, i, vc.Label, decryptionKey, tracker)
		if bar != nil {
			bar.Increment()
		}
		if err != nil || chunkPath == "" {
			d.logDiagnostic("chunk %d failed for %s view: %s", i, vc.Label, secrets.ScrubError(err))
			failed++
			cause = chunkFailureCause(cause, err)
			continue
		}
		chunks = append(chunks, chunkPath)
	}
	return chunks, failed, cause
}

// chunkFailureCause classifies failed chunks for the lecture summary. A login
// failure wins over a refusal by a media origin outside mediaOrigins, and the
// first such refusal is kept; other failures leave the summary unclassified.
func chunkFailureCause(current, err error) error {
	var originErr *client.UnconfiguredMediaOriginError
	switch {
	case errors.Is(err, client.ErrAuthentication):
		return client.ErrAuthentication
	case current == nil && errors.As(err, &originErr):
		return originErr
	default:
		return current
	}
}

func (d *Downloader) newViewBar(p *mpb.Progress, total, seqNo int, label string) *mpb.Bar {
	if p == nil {
		return nil
	}
	return p.AddBar(int64(total),
		mpb.PrependDecorators(
			decor.Name(fmt.Sprintf("Downloading Lec %03d %s view ", seqNo, label), decor.WCSyncWidth),
			decor.CountersNoUnit("%d / %d", decor.WCSyncWidth),
		),
		mpb.AppendDecorators(decor.Percentage(decor.WCSyncWidth)),
	)
}

func (d *Downloader) downloadAndDecryptChunk(ctx context.Context, chunkURL string, playlistID, chunkIndex int, view string, decryptionKey []byte, tracker *ProgressTracker) (string, error) {
	if chunkPath, size, ok := d.completedChunk(playlistID, view, chunkIndex); ok {
		ChunkResumed(tracker, size)
		return chunkPath, nil
	}
	filePath, err := d.downloadWithRetry(ctx, chunkURL, playlistID, chunkIndex, view, tracker)
	if err != nil {
		return "", fmt.Errorf("download failed for chunk %d: %w", chunkIndex, err)
	}
	chunkPath, err := d.decryptChunk(filePath, decryptionKey)
	if err != nil {
		return "", fmt.Errorf("decrypt failed for chunk %d: %w", chunkIndex, err)
	}
	return chunkPath, nil
}

func sumPipelineStats(stats PipelineStats) int {
	return stats.FirstViewChunks + stats.SecondViewChunks + stats.FailedChunks
}

func (d *Downloader) totalChunksForPlaylist(playlist client.ParsedPlaylist) int {
	totalChunks := 0
	if d.config.IncludesLeft() {
		totalChunks += len(playlist.FirstViewURLs)
	}
	if d.config.IncludesRight() {
		totalChunks += len(playlist.SecondViewURLs)
	}
	return totalChunks
}

func (d *Downloader) newLecturePipeline(ctx context.Context, playlist client.ParsedPlaylist, decryptionKey []byte, tracker *ProgressTracker) *LecturePipeline {
	pipelineConfig := PipelineConfig{
		Context:         ctx,
		DownloadWorkers: d.config.DownloadWorkersPerLecture,
		DecryptWorkers:  d.config.DecryptWorkersPerLecture,
		DecryptionKey:   decryptionKey,
		LectureID:       playlist.ID,
		LectureSeqNo:    playlist.SeqNo,
		ProgressTracker: tracker,
	}
	return NewLecturePipeline(pipelineConfig, d)
}

func (d *Downloader) newPipelineBar(p *mpb.Progress, seqNo, totalChunks int) *mpb.Bar {
	if p == nil {
		return nil
	}
	return p.AddBar(int64(totalChunks),
		mpb.PrependDecorators(
			decor.Name(fmt.Sprintf("Downloading Lec %03d ", seqNo), decor.WCSyncWidth),
			decor.CountersNoUnit("%d / %d", decor.WCSyncWidth),
		),
		mpb.AppendDecorators(decor.Percentage(decor.WCSyncWidth)),
	)
}

func (d *Downloader) submitPipelineTasks(pipeline *LecturePipeline, playlist client.ParsedPlaylist) error {
	if err := submitPipelineViewTasks(pipeline, playlist.FirstViewURLs, d.config.IncludesLeft(), "first", playlist); err != nil {
		return err
	}
	return submitPipelineViewTasks(pipeline, playlist.SecondViewURLs, d.config.IncludesRight(), "second", playlist)
}

func submitPipelineViewTasks(pipeline *LecturePipeline, urls []string, enabled bool, view string, playlist client.ParsedPlaylist) error {
	if !enabled {
		return nil
	}
	for i, chunkURL := range urls {
		if err := pipeline.SubmitDownload(ChunkTask{ChunkID: i, URL: chunkURL, View: view, LectureID: playlist.ID, LectureSeqNo: playlist.SeqNo}); err != nil {
			return err
		}
	}
	return nil
}

func (d *Downloader) monitorPipelineProgress(downloadBar *mpb.Bar, pipeline *LecturePipeline, totalChunks int) chan struct{} {
	if downloadBar == nil {
		return nil
	}
	monitorDone := make(chan struct{})
	go func() {
		ticker := time.NewTicker(200 * time.Millisecond)
		defer ticker.Stop()
		for {
			select {
			case <-monitorDone:
				return
			case <-ticker.C:
				stats := pipeline.GetStats()
				processed := int64(sumPipelineStats(stats))
				if processed > int64(totalChunks) {
					processed = int64(totalChunks)
				}
				downloadBar.SetCurrent(processed)
			}
		}
	}()
	return monitorDone
}

func (d *Downloader) stopPipelineMonitor(monitorDone chan struct{}, downloadBar *mpb.Bar, totalChunks int) {
	if monitorDone == nil {
		return
	}
	close(monitorDone)
	downloadBar.SetCurrent(int64(totalChunks))
}

func (d *Downloader) joinAudioOutput(ctx context.Context, file M3U8File) (JoinResult, error) {
	result := JoinResult{}
	base := lectureOutputBase(file.Playlist)
	container := audioContainer(d.config.AudioFormat)
	left, err := d.joinIfPresent(ctx, file.FirstViewFile, d.config.IncludesLeft(), outputFilename(base, selection.ViewLeft, container), func(ctx context.Context, path, name string) (string, error) {
		return d.JoinChunksFromM3U8AudioOnly(ctx, path, name, d.config.AudioFormat)
	})
	if err != nil {
		return result, err
	}
	right, err := d.joinIfPresent(ctx, file.SecondViewFile, d.config.IncludesRight(), outputFilename(base, selection.ViewRight, container), func(ctx context.Context, path, name string) (string, error) {
		return d.JoinChunksFromM3U8AudioOnly(ctx, path, name, d.config.AudioFormat)
	})
	if err != nil {
		return result, err
	}
	result.LeftOutput = left
	result.RightOutput = right
	result.LeftContainer = containerWhenPresent(left, container)
	result.RightContainer = containerWhenPresent(right, container)
	if left != "" && right != "" && d.config.HasBothViews() {
		both, joinErr := d.CreateBothViewsAudioOutput(ctx, left, base, d.config.AudioFormat)
		if joinErr != nil {
			return result, joinErr
		}
		result.BothOutput = both
		result.BothContainer = containerWhenPresent(both, container)
	}
	return result, nil
}

func (d *Downloader) joinVideoOutput(ctx context.Context, file M3U8File) (JoinResult, error) {
	result := JoinResult{}
	base := lectureOutputBase(file.Playlist)
	left, err := d.joinIfPresent(ctx, file.FirstViewFile, d.config.IncludesLeft(), outputFilename(base, selection.ViewLeft, "mp4"), d.JoinChunksFromM3U8)
	if err != nil {
		return result, err
	}
	right, err := d.joinIfPresent(ctx, file.SecondViewFile, d.config.IncludesRight(), outputFilename(base, selection.ViewRight, "mp4"), d.JoinChunksFromM3U8)
	if err != nil {
		return result, err
	}
	result.LeftOutput = left
	result.RightOutput = right
	result.LeftContainer = containerWhenPresent(left, "mp4")
	result.RightContainer = containerWhenPresent(right, "mp4")
	if left != "" && right != "" && d.config.HasBothViews() {
		both, joinErr := d.JoinViews(ctx, left, right, base)
		if joinErr != nil {
			return result, joinErr
		}
		result.BothOutput = both
		result.BothContainer = containerWhenPresent(both, "mkv")
	}
	return result, nil
}

func audioContainer(format string) string {
	if format == "aac" {
		return "m4a"
	}
	return format
}

func containerWhenPresent(path, container string) string {
	if strings.TrimSpace(path) == "" {
		return ""
	}
	return container
}
func (d *Downloader) joinIfPresent(ctx context.Context, path string, enabled bool, title string, join func(context.Context, string, string) (string, error)) (string, error) {
	if path == "" || !enabled {
		return "", nil
	}
	return join(ctx, path, title)
}

// sanitizeFilename strips path separators and applies filepath.Base to prevent
// path traversal when interpolating upstream-derived values (e.g. Playlist.Title)
// into output filenames.
func sanitizeFilename(s string) string {
	s = strings.ReplaceAll(s, string(filepath.Separator), "_")
	s = strings.ReplaceAll(s, "/", "_")
	return filepath.Base(s)
}
