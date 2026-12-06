// Package config handles loading, validating, and defaulting application configuration.
package config

import (
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/url"
	"os"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/rabesss/impartus-cli/internal/selection"
)

// ErrCredentialsRequired identifies configuration that is otherwise loadable
// but cannot authenticate to the upstream service.
var ErrCredentialsRequired = errors.New("username and password are required")

// ConfigLocation is the default path to the configuration file.
const ConfigLocation = "./config.json"

// DefaultTokenCachePath is the backwards-compatible location used for the
// bearer-token cache when no explicit path is configured. The cache contains
// credentials and is always written with owner-only permissions.
const DefaultTokenCachePath = ".token"

// ProgressConfig controls progress bar behavior during downloads.
type ProgressConfig struct {
	Enabled         bool   `json:"enabled"`
	ShowSpeed       bool   `json:"showSpeed"`
	ShowETA         bool   `json:"showETA"`
	UpdateInterval  string `json:"updateInterval"`
	SpeedWindowSize int    `json:"speedWindowSize"`
}

// Config holds all application configuration values.
type Config struct {
	Username string `json:"username"`
	Password string `json:"password"`
	BaseURL  string `json:"baseUrl"`
	// MediaOrigins lists additional exact origins (typically a CDN) that may
	// receive the upstream bearer token for playlist and media requests. The
	// API base URL is always authorized separately.
	MediaOrigins []string `json:"mediaOrigins,omitempty"`
	// StrictMediaOrigins refuses playlist, segment, key, slide and redirect
	// requests to any origin other than BaseURL and MediaOrigins before they
	// are sent. Off by default: an unconfigured origin (for example a public
	// CDN named by an upstream playlist) is then contacted without the
	// bearer token.
	StrictMediaOrigins bool   `json:"strictMediaOrigins,omitempty"`
	Quality            string `json:"quality"`
	Views              string `json:"views"`
	DownloadLocation   string `json:"downloadLocation"`
	// Token is populated by client.LoginAndSetToken for backwards compatibility.
	// Config values, including Token, are caller-owned and must not be read or
	// mutated concurrently with login. Concurrent API requests should leave
	// Token empty and use the Client's synchronized cached token instead.
	Token           string      `json:"token"`
	TokenCachePath  string      `json:"tokenCachePath,omitempty"`
	TempDirLocation string      `json:"tempDirLocation"`
	NumWorkers      int         `json:"numWorkers"`
	Slides          bool        `json:"slides"`
	AudioOnly       bool        `json:"audioOnly"`
	AudioFormat     string      `json:"audioFormat"`
	RateLimit       float64     `json:"rateLimit"`
	APIRateLimit    float64     `json:"apiRateLimit"`
	EnableJitter    bool        `json:"enableJitter"`
	SkipNoAudio     bool        `json:"skipNoAudio"`
	Watch           WatchConfig `json:"watch,omitempty"`

	EnablePipeline            bool           `json:"enablePipeline"`
	DownloadWorkersPerLecture int            `json:"downloadWorkersPerLecture"`
	DecryptWorkersPerLecture  int            `json:"decryptWorkersPerLecture"`
	ProgressTracking          ProgressConfig `json:"progressTracking"`
	HTTPTimeout               string         `json:"httpTimeout"`
	// RetryBudget bounds how long one upstream request (a media chunk, stream
	// info, playlist or key) keeps retrying transient failures. "0s" disables
	// retries.
	RetryBudget string `json:"retryBudget,omitempty"`
	ListenAddr  string `json:"listenAddr,omitempty"`
	// AllowRemoteAccess must be explicitly enabled to bind a non-loopback
	// ListenAddr (e.g. 0.0.0.0). Defaults to false for safety.
	AllowRemoteAccess bool `json:"allowRemoteAccess,omitempty"`
}

// ApplyDefaults fills in zero-valued fields with sensible defaults.
func (c *Config) ApplyDefaults() {
	c.applyPathDefaults()
	c.applyWorkerDefaults()
	c.applyRateLimitDefaults()
	c.applyProgressDefaults()
	c.applyListenDefaults()
	c.applyWatchDefaults()
	if c.Quality == "" {
		c.Quality = "720"
	}
}

func (c *Config) applyPathDefaults() {
	if c.TempDirLocation == "" {
		c.TempDirLocation = "./temp"
	}
	if c.DownloadLocation == "" {
		c.DownloadLocation = "./downloads"
	}
	if strings.TrimSpace(c.TokenCachePath) == "" {
		c.TokenCachePath = DefaultTokenCachePath
	}
}

func (c *Config) applyWorkerDefaults() {
	if c.NumWorkers == 0 {
		c.NumWorkers = 5
	}
	if c.DownloadWorkersPerLecture == 0 {
		c.DownloadWorkersPerLecture = 12
	}
	if c.DecryptWorkersPerLecture == 0 {
		c.DecryptWorkersPerLecture = 4
	}
}

func (c *Config) applyRateLimitDefaults() {
	if c.RateLimit == 0 {
		c.RateLimit = 100
	}
	if c.APIRateLimit == 0 {
		c.APIRateLimit = 2
	}
	// EnableJitter is intentionally NOT forced here: it defaults ON at load time
	// (Parse/LoadResolved) so an explicit false in config/env is honored instead
	// of silently overridden on every ApplyDefaults() call.
}

func (c *Config) applyProgressDefaults() {
	if c.AudioFormat == "" {
		c.AudioFormat = "mp3"
	}
	if c.ProgressTracking.UpdateInterval == "" {
		c.ProgressTracking.UpdateInterval = "2s"
	}
	if c.ProgressTracking.SpeedWindowSize == 0 {
		c.ProgressTracking.SpeedWindowSize = 10
	}
	if c.HTTPTimeout == "" {
		c.HTTPTimeout = "10m"
	}
	if c.RetryBudget == "" {
		c.RetryBudget = DefaultRetryBudget
	}
	if c.Views == "" {
		c.Views = "both"
	} else {
		c.Views = NormalizeViews(c.Views)
	}
}

func (c *Config) applyListenDefaults() {
	if c.ListenAddr == "" {
		c.ListenAddr = "127.0.0.1"
	}
}

// NormalizeViews maps view aliases to canonical downloader names.
// "first" → "left", "second" → "right", others pass through lowercased.
func NormalizeViews(views string) string {
	return selection.NormalizeView(views)
}

// IncludesLeft reports whether the configured view set includes the left
// (first) camera view.
func (c *Config) IncludesLeft() bool {
	view, ok := selection.ParseView(c.Views)
	return ok && view.Includes(selection.ViewLeft)
}

// IncludesRight reports whether the configured view set includes the right
// (second) camera view.
func (c *Config) IncludesRight() bool {
	view, ok := selection.ParseView(c.Views)
	return ok && view.Includes(selection.ViewRight)
}

// HasBothViews reports whether both camera views are configured.
func (c *Config) HasBothViews() bool {
	view, ok := selection.ParseView(c.Views)
	return ok && view == selection.ViewBoth
}

// Validate checks the configuration for errors and returns the first one found.
func (c *Config) Validate() error {
	if c.Username == "" || c.Password == "" {
		return ErrCredentialsRequired
	}
	return c.validateWithoutCredentials()
}

func (c *Config) validateWithoutCredentials() error {
	if err := c.validateCore(); err != nil {
		return err
	}
	if err := c.validateProgressTracking(); err != nil {
		return err
	}
	if err := c.validatePipeline(); err != nil {
		return err
	}
	if err := c.validateTimeout(); err != nil {
		return err
	}
	if err := c.validateRetryBudget(); err != nil {
		return err
	}
	return c.validateWatch()
}

func (c *Config) validateCore() error {
	if err := c.validateBaseURL(); err != nil {
		return err
	}
	if err := c.validateMediaOrigins(); err != nil {
		return err
	}
	if c.NumWorkers < 1 || c.NumWorkers > 50 {
		return fmt.Errorf("numWorkers must be between 1 and 50, got %d", c.NumWorkers)
	}
	if err := c.validateMediaSettings(); err != nil {
		return err
	}
	return c.validateRateLimits()
}

func (c *Config) validateBaseURL() error {
	if c.BaseURL == "" {
		return fmt.Errorf("baseUrl is required")
	}
	u, err := url.Parse(c.BaseURL)
	if err != nil || !validConfigHTTPURL(u) {
		return fmt.Errorf("baseUrl must be a valid HTTP(S) URL")
	}
	if u.RawQuery != "" || u.ForceQuery || u.Fragment != "" {
		return fmt.Errorf("baseUrl must be a valid HTTP(S) URL")
	}
	// The client rejects dot segments in the API prefix; reject them here too
	// so the error appears when the config is checked, not at login.
	for _, segment := range strings.Split(u.Path, "/") {
		if segment == "." || segment == ".." {
			return fmt.Errorf("baseUrl must be a valid HTTP(S) URL")
		}
	}
	if strings.EqualFold(u.Scheme, "http") && !isLoopbackHost(u.Hostname()) {
		return fmt.Errorf("baseUrl must use HTTPS for remote origins")
	}
	return nil
}

func (c *Config) validateMediaOrigins() error {
	for _, rawOrigin := range c.MediaOrigins {
		u, err := url.Parse(strings.TrimSpace(rawOrigin))
		if err != nil || !validConfigHTTPURL(u) || (u.Path != "" && u.Path != "/") || u.RawQuery != "" || u.Fragment != "" {
			return fmt.Errorf("mediaOrigins must contain valid HTTP(S) origins")
		}
		if strings.EqualFold(u.Scheme, "http") && !isLoopbackHost(u.Hostname()) {
			return fmt.Errorf("mediaOrigins must use HTTPS for remote origins")
		}
	}
	return nil
}

func validConfigHTTPURL(u *url.URL) bool {
	if u == nil || u.Opaque != "" || u.User != nil || u.Host == "" || u.Hostname() == "" || strings.Contains(u.Hostname(), "%") || strings.HasSuffix(u.Host, ":") {
		return false
	}
	if !strings.EqualFold(u.Scheme, "http") && !strings.EqualFold(u.Scheme, "https") {
		return false
	}
	if !validConfigPort(u.Port()) {
		return false
	}
	_, err := url.ParseQuery(u.RawQuery)
	return err == nil
}

func validConfigPort(port string) bool {
	if port == "" {
		return true
	}
	portNumber, err := strconv.Atoi(port)
	return err == nil && portNumber >= 0 && portNumber <= 65535
}

func isLoopbackHost(hostname string) bool {
	hostname = strings.TrimSuffix(strings.TrimSpace(hostname), ".")
	if strings.EqualFold(hostname, "localhost") {
		return true
	}
	ip := net.ParseIP(hostname)
	return ip != nil && ip.IsLoopback()
}

func (c *Config) validateMediaSettings() error {
	if !selection.ValidQuality(c.Quality) {
		return fmt.Errorf("quality must be one of: 144, 450, 720")
	}
	view, ok := selection.ParseView(c.Views)
	if !ok {
		return fmt.Errorf("views must be one of: first, second, both, left, right")
	}
	c.Views = string(view)
	if c.AudioOnly && !selection.ValidAudioFormat(c.AudioFormat) {
		return fmt.Errorf("audioFormat must be one of: mp3, m4a, aac, opus")
	}
	return nil
}

func (c *Config) validateRateLimits() error {
	if c.RateLimit < 0.1 || c.RateLimit > 100 {
		return fmt.Errorf("rateLimit must be between 0.1 and 100 requests per second, got %.2f", c.RateLimit)
	}
	if c.APIRateLimit < 0.1 || c.APIRateLimit > 20 {
		return fmt.Errorf("apiRateLimit must be between 0.1 and 20 requests per second, got %.2f", c.APIRateLimit)
	}
	return nil
}

func (c *Config) validateProgressTracking() error {
	if !c.ProgressTracking.Enabled {
		return nil
	}
	if c.ProgressTracking.UpdateInterval != "" {
		duration, err := time.ParseDuration(c.ProgressTracking.UpdateInterval)
		if err != nil {
			return fmt.Errorf("invalid progressTracking.updateInterval: %w", err)
		}
		if duration < 500*time.Millisecond || duration > 10*time.Second {
			return fmt.Errorf("progressTracking.updateInterval must be between 500ms and 10s, got %v", duration)
		}
	}
	if c.ProgressTracking.SpeedWindowSize < 3 || c.ProgressTracking.SpeedWindowSize > 30 {
		return fmt.Errorf("progressTracking.speedWindowSize must be between 3 and 30, got %d", c.ProgressTracking.SpeedWindowSize)
	}
	return nil
}

func (c *Config) validatePipeline() error {
	// Always validate worker count ranges regardless of pipeline enablement
	// since these values can be set via API and should always be valid
	if c.DownloadWorkersPerLecture < 1 || c.DownloadWorkersPerLecture > 12 {
		return fmt.Errorf("downloadWorkersPerLecture must be between 1 and 12, got %d", c.DownloadWorkersPerLecture)
	}
	if c.DecryptWorkersPerLecture < 1 || c.DecryptWorkersPerLecture > 10 {
		return fmt.Errorf("decryptWorkersPerLecture must be between 1 and 10, got %d", c.DecryptWorkersPerLecture)
	}

	return nil
}

func (c *Config) validateTimeout() error {
	if c.HTTPTimeout == "" {
		return nil
	}
	timeout, err := time.ParseDuration(c.HTTPTimeout)
	if err != nil {
		return fmt.Errorf("invalid httpTimeout: %w", err)
	}
	if timeout < 30*time.Second || timeout > 60*time.Minute {
		return fmt.Errorf("httpTimeout must be between 30s and 60m, got %v", timeout)
	}
	return nil
}

// Parse reads and unmarshals the configuration file at the given path.
func Parse(path string) (*Config, error) {
	if path == "" {
		path = ConfigLocation
	}

	// G304: config path is user-provided by design
	// #nosec G304
	contents, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("could not open config file: %w", err)
	}

	var cfg Config
	if err := json.Unmarshal(contents, &cfg); err != nil {
		return nil, fmt.Errorf("could not parse config json: %w", err)
	}
	// Default throughput and API jitter improvements ON unless the config file
	// explicitly disables them. An explicit false remains a compatibility
	// contract rather than being silently overwritten.
	if !jsonKeyPresent(contents, "enableJitter") {
		cfg.EnableJitter = true
	}
	if !jsonKeyPresent(contents, "enablePipeline") {
		cfg.EnablePipeline = true
	}

	return &cfg, nil
}

// LoadResolved loads config from the given path (or default), applies env overrides, defaults, and strict validation.
func LoadResolved(path string) (*Config, error) {
	return loadResolved(path, (*Config).Validate)
}

// LoadResolvedForTUI loads and validates every non-credential setting while
// allowing the private TUI session to render its authentication recovery state.
func LoadResolvedForTUI(path string) (*Config, error) {
	return loadResolved(path, (*Config).validateWithoutCredentials)
}

func loadResolved(path string, validate func(*Config) error) (*Config, error) {
	var cfg *Config
	var fileLoaded bool
	var err error

	if path != "" {
		cfg, err = Parse(path)
		if err != nil {
			return nil, err
		}
		fileLoaded = true
	} else {
		cfg = &Config{}
		if _, statErr := os.Stat(ConfigLocation); statErr == nil {
			cfg, err = Parse(ConfigLocation)
			if err != nil {
				return nil, err
			}
			fileLoaded = true
		} else if !os.IsNotExist(statErr) {
			return nil, fmt.Errorf("could not open config file: %w", statErr)
		}
	}

	if err := applyEnvOverrides(cfg); err != nil {
		return nil, err
	}
	// For configs not loaded from a file, use the concurrent pipeline and default
	// API jitter ON unless the env explicitly disabled jitter. File-loaded configs
	// already resolved omitted versus explicit values in Parse.
	if !fileLoaded {
		if _, envSet := os.LookupEnv("IMPARTUS_ENABLE_PIPELINE"); !envSet {
			cfg.EnablePipeline = true
		}
		if _, envSet := os.LookupEnv("IMPARTUS_ENABLE_JITTER"); !envSet {
			cfg.EnableJitter = true
		}
	}
	cfg.ApplyDefaults()
	if err := validate(cfg); err != nil {
		return nil, err
	}

	return cfg, nil
}

type envBinding struct {
	name  string
	apply func(*Config, string, string) error
}

var coreEnvBindings = []envBinding{
	{name: "IMPARTUS_USERNAME", apply: stringEnv(func(cfg *Config) *string { return &cfg.Username })},
	{name: "IMPARTUS_PASSWORD", apply: stringEnv(func(cfg *Config) *string { return &cfg.Password })},
	{name: "IMPARTUS_BASE_URL", apply: stringEnv(func(cfg *Config) *string { return &cfg.BaseURL })},
	{name: "IMPARTUS_MEDIA_ORIGINS", apply: stringSliceEnv(func(cfg *Config) *[]string { return &cfg.MediaOrigins })},
	{name: "IMPARTUS_QUALITY", apply: stringEnv(func(cfg *Config) *string { return &cfg.Quality })},
	{name: "IMPARTUS_VIEWS", apply: stringEnv(func(cfg *Config) *string { return &cfg.Views })},
	{name: "IMPARTUS_DOWNLOAD_LOCATION", apply: stringEnv(func(cfg *Config) *string { return &cfg.DownloadLocation })},
	{name: "IMPARTUS_TOKEN_CACHE", apply: stringEnv(func(cfg *Config) *string { return &cfg.TokenCachePath })},
	{name: "IMPARTUS_TEMP_DIR", apply: stringEnv(func(cfg *Config) *string { return &cfg.TempDirLocation })},
	{name: "IMPARTUS_TEMP_DIR_LOCATION", apply: stringEnv(func(cfg *Config) *string { return &cfg.TempDirLocation })},
	{name: "IMPARTUS_AUDIO_FORMAT", apply: stringEnv(func(cfg *Config) *string { return &cfg.AudioFormat })},
	{name: "IMPARTUS_HTTP_TIMEOUT", apply: stringEnv(func(cfg *Config) *string { return &cfg.HTTPTimeout })},
	{name: "IMPARTUS_RETRY_BUDGET", apply: stringEnv(func(cfg *Config) *string { return &cfg.RetryBudget })},
	{name: "IMPARTUS_LISTEN_ADDR", apply: stringEnv(func(cfg *Config) *string { return &cfg.ListenAddr })},
	{name: "IMPARTUS_STRICT_MEDIA_ORIGINS", apply: boolEnv(func(cfg *Config) *bool { return &cfg.StrictMediaOrigins })},
	{name: "IMPARTUS_AUDIO_ONLY", apply: boolEnv(func(cfg *Config) *bool { return &cfg.AudioOnly })},
	{name: "IMPARTUS_SLIDES", apply: boolEnv(func(cfg *Config) *bool { return &cfg.Slides })},
	{name: "IMPARTUS_SKIP_NO_AUDIO", apply: boolEnv(func(cfg *Config) *bool { return &cfg.SkipNoAudio })},
	{name: "IMPARTUS_ALLOW_REMOTE_ACCESS", apply: boolEnv(func(cfg *Config) *bool { return &cfg.AllowRemoteAccess })},
	{name: "IMPARTUS_ENABLE_PIPELINE", apply: boolEnv(func(cfg *Config) *bool { return &cfg.EnablePipeline })},
	{name: "IMPARTUS_ENABLE_JITTER", apply: boolEnv(func(cfg *Config) *bool { return &cfg.EnableJitter })},
	{name: "IMPARTUS_PROGRESS_TRACKING_ENABLED", apply: boolEnv(func(cfg *Config) *bool { return &cfg.ProgressTracking.Enabled })},
	{name: "IMPARTUS_NUM_WORKERS", apply: intEnv(func(cfg *Config) *int { return &cfg.NumWorkers })},
	{name: "IMPARTUS_RATE_LIMIT", apply: floatEnv(func(cfg *Config) *float64 { return &cfg.RateLimit })},
	{name: "IMPARTUS_API_RATE_LIMIT", apply: floatEnv(func(cfg *Config) *float64 { return &cfg.APIRateLimit })},
}

// EnvVarNames returns the sorted list of all IMPARTUS_* environment variables
// honored by LoadResolved.
func EnvVarNames() []string {
	names := make([]string, 0, len(coreEnvBindings)+len(watchEnvBindings))
	for _, binding := range coreEnvBindings {
		names = append(names, binding.name)
	}
	for _, binding := range watchEnvBindings {
		names = append(names, binding.name)
	}
	slices.Sort(names)
	return names
}

func applyEnvBindings(cfg *Config, bindings []envBinding) error {
	for _, binding := range bindings {
		if value, ok := os.LookupEnv(binding.name); ok {
			if err := binding.apply(cfg, binding.name, value); err != nil {
				return err
			}
		}
	}
	return nil
}

func applyEnvOverrides(cfg *Config) error {
	if err := applyEnvBindings(cfg, coreEnvBindings); err != nil {
		return err
	}
	if err := applyWatchEnvOverrides(cfg); err != nil {
		return err
	}

	applyCanonicalFields(cfg)
	return nil
}

func applyCanonicalFields(cfg *Config) {
	if cfg.Views != "" {
		cfg.Views = strings.ToLower(strings.TrimSpace(cfg.Views))
	}
}

// jsonKeyPresent reports whether the given top-level key is present in the raw
// JSON config bytes. It is used to distinguish an explicit value from an
// omitted one for fields (like enableJitter) whose zero value is meaningful.
func jsonKeyPresent(data []byte, key string) bool {
	var m map[string]json.RawMessage
	if err := json.Unmarshal(data, &m); err != nil {
		return false
	}
	target := strings.ToLower(key)
	for k := range m {
		if strings.ToLower(k) == target {
			return true
		}
	}
	return false
}

func stringEnv(target func(*Config) *string) func(*Config, string, string) error {
	return func(cfg *Config, _ string, value string) error {
		*target(cfg) = value
		return nil
	}
}

func stringSliceEnv(target func(*Config) *[]string) func(*Config, string, string) error {
	return func(cfg *Config, _ string, value string) error {
		values := make([]string, 0)
		for _, item := range strings.Split(value, ",") {
			if item = strings.TrimSpace(item); item != "" {
				values = append(values, item)
			}
		}
		*target(cfg) = values
		return nil
	}
}

func boolEnv(target func(*Config) *bool) func(*Config, string, string) error {
	return func(cfg *Config, key, value string) error {
		parsed, err := strconv.ParseBool(value)
		if err != nil {
			return fmt.Errorf("invalid %s: %w", key, err)
		}
		*target(cfg) = parsed
		return nil
	}
}

func intEnv(target func(*Config) *int) func(*Config, string, string) error {
	return func(cfg *Config, key, value string) error {
		parsed, err := strconv.Atoi(value)
		if err != nil {
			return fmt.Errorf("invalid %s: %w", key, err)
		}
		*target(cfg) = parsed
		return nil
	}
}

func floatEnv(target func(*Config) *float64) func(*Config, string, string) error {
	return func(cfg *Config, key, value string) error {
		parsed, err := strconv.ParseFloat(value, 64)
		if err != nil {
			return fmt.Errorf("invalid %s: %w", key, err)
		}
		*target(cfg) = parsed
		return nil
	}
}

// OneOf checks if a value is in the allowed set.
func OneOf(val string, allowed ...string) bool {
	for _, a := range allowed {
		if val == a {
			return true
		}
	}
	return false
}
