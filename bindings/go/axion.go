// Package axion starts the Axion database API as a child process.
package axion

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"time"
)

// Driver selects a database supported by the bundled server.
type Driver string

const (
	Postgres  Driver = "postgres"
	MSSQL     Driver = "mssql"
	SQLite    Driver = "sqlite"
	Turso     Driver = "turso"
	SurrealQL Driver = "surrealql"
)

// Options configures the server and its startup report.
type Options struct {
	Driver      Driver
	DatabaseURL string
	Schemas     []string
	Namespace   string // Required for SurrealDB.
	Database    string // Required for SurrealDB.
	Listen      string
	GrpcListen  string
	Settings    map[string]any
	Details     bool
	Summary     bool
	LogFilter   string
	Executable  string
	Stdout      io.Writer
	Stderr      io.Writer
}

// StartError describes a failure to start the child or reach readiness.
type StartError struct {
	Err    error
	Stderr string
	Code   string
}

func (e *StartError) Error() string {
	if e.Stderr == "" {
		return e.Err.Error()
	}
	return fmt.Sprintf("%v\n%s", e.Err, e.Stderr)
}

func (e *StartError) Unwrap() error { return e.Err }

// AddressInUse reports whether the requested listener was already occupied.
func (e *StartError) AddressInUse() bool {
	if e.Code != "" {
		return e.Code == launcherAddressInUse
	}
	message := strings.ToLower(e.Stderr)
	return strings.Contains(message, "address already in use") || strings.Contains(message, "eaddrinuse")
}

// DocsPreset returns a copy of a docs preset defined by the Rust server, or nil for an unknown name.
func DocsPreset(name string) map[string]bool {
	var presets map[string]map[string]bool
	_ = json.Unmarshal([]byte(launcherDocsPresets), &presets)
	return presets[name]
}

// Server is a running Axion process. Close releases its resources and waits for it to exit.
type Server struct {
	BaseURL string
	GrpcURL string
	Client  *http.Client

	process   *os.Process
	stdin     io.WriteCloser
	done      chan struct{}
	exitErr   error
	closeOnce sync.Once
	closeErr  error
}

// Set when building the local archive for Linux x86-64.
var bundledExecutable []byte

func executable(directory, override string) (string, error) {
	if override != "" {
		return override, nil
	}
	if path := os.Getenv("AXION_BIN"); path != "" {
		return path, nil
	}
	if len(bundledExecutable) == 0 {
		return exec.LookPath("axion")
	}
	path := filepath.Join(directory, "axion")
	return path, os.WriteFile(path, bundledExecutable, 0o700)
}

// RunFull runs the bundled foreground example and closes its stdin on cancellation.
func RunFull(ctx context.Context, arguments []string) error {
	directory, err := os.MkdirTemp("", "axion-")
	if err != nil {
		return err
	}
	defer os.RemoveAll(directory)
	path, err := executable(directory, "")
	if err != nil {
		return err
	}
	args := append([]string{launcherFullCommand, launcherLanguageArg, "go", launcherStdinCloseArg}, arguments...)
	cmd := exec.CommandContext(ctx, path, args...)
	cmd.Stdout, cmd.Stderr = os.Stdout, os.Stderr
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return err
	}
	defer stdin.Close()
	cmd.Cancel = stdin.Close
	cmd.WaitDelay = launcherShutdownTimeoutMs * time.Millisecond
	if err := cmd.Run(); ctx.Err() == nil {
		return err
	}
	return nil
}

// Start waits for Axion to report readiness. The context bounds startup.
// The returned server remains active until Close is called or the child exits.
func Start(ctx context.Context, options Options) (*Server, error) {
	ctx, cancel := context.WithTimeout(ctx, launcherStartupTimeoutMs*time.Millisecond)
	defer cancel()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if strings.TrimSpace(options.DatabaseURL) == "" {
		return nil, errors.New("Axion requires a database URL")
	}
	if options.Listen == "" {
		options.Listen = launcherDefaultBind
	}
	if options.LogFilter == "" {
		options.LogFilter = launcherDefaultLogFilter
	}
	if options.Stdout == nil {
		options.Stdout = os.Stdout
	}
	if options.Stderr == nil {
		options.Stderr = os.Stderr
	}
	if options.Settings == nil {
		options.Settings = map[string]any{}
	}
	directory, err := os.MkdirTemp("", "axion-")
	if err != nil {
		return nil, err
	}
	started := false
	defer func() {
		if !started {
			_ = os.RemoveAll(directory)
		}
	}()

	path, err := executable(directory, options.Executable)
	if err != nil {
		return nil, &StartError{Err: fmt.Errorf("find Axion executable: %w", err)}
	}
	database := map[string]any{
		"driver": options.Driver, "url_env": launcherDatabaseUrlEnv, "schemas": options.Schemas,
	}
	if options.Namespace != "" {
		database["namespace"] = options.Namespace
	}
	if options.Database != "" {
		database["database"] = options.Database
	}
	config, err := json.Marshal(map[string]any{
		"server":   map[string]any{"bind": options.Listen},
		"database": database,
		"api":      options.Settings,
	})
	if err != nil {
		return nil, err
	}
	configPath := filepath.Join(directory, "server.json")
	if err := os.WriteFile(configPath, config, 0o600); err != nil {
		return nil, err
	}
	args := append(launcherArgs[:], launcherConfigArg, configPath,
		launcherLanguageArg, "go", launcherLogFilterArg, options.LogFilter)
	if options.GrpcListen != "" {
		args = append(args, launcherGrpcBindArg, options.GrpcListen)
	}
	if options.Details {
		args = append(args, launcherDetailsArg)
	}
	if options.Summary {
		args = append(args, launcherSummaryArg)
	}

	cmd := exec.Command(path, args...)
	cmd.Env = append(os.Environ(), launcherDatabaseUrlEnv+"="+options.DatabaseURL)
	var diagnostics logTail
	cmd.Stderr = io.MultiWriter(&diagnostics, options.Stderr)
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, err
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		_ = stdin.Close()
		return nil, err
	}
	if err := cmd.Start(); err != nil {
		return nil, &StartError{Err: fmt.Errorf("run Axion: %w", err)}
	}
	started = true
	server := &Server{
		Client:  &http.Client{Timeout: 30 * time.Second},
		process: cmd.Process,
		stdin:   stdin,
		done:    make(chan struct{}),
	}
	ready := make(chan launchResult, 1)
	go func() {
		readReport(stdout, options.Stdout, options.Driver, ready)
		server.exitErr = cmd.Wait()
		_ = os.RemoveAll(directory)
		close(server.done)
	}()
	finish := func(result launchResult) (*Server, error) {
		if result.err != nil {
			_ = server.Close()
			return nil, result.err
		}
		if err := ctx.Err(); err != nil {
			_ = server.Close()
			return nil, err
		}
		server.BaseURL = result.url
		server.GrpcURL = result.grpcURL
		return server, nil
	}
	select {
	case result := <-ready:
		return finish(result)
	case <-server.done:
		// The stdout reader drains before done, so an error event takes priority over the exit status.
		select {
		case result := <-ready:
			return finish(result)
		default:
		}
		err := errors.New("Axion exited before readiness")
		if server.exitErr != nil {
			err = fmt.Errorf("%w: %w", err, server.exitErr)
		}
		return nil, &StartError{Err: err, Stderr: strings.TrimSpace(string(diagnostics))}
	case <-ctx.Done():
		_ = server.Close()
		return nil, &StartError{Err: fmt.Errorf("wait for Axion readiness: %w", ctx.Err())}
	}
}

type launchResult struct {
	url     string
	grpcURL string
	err     error
}

func normalizeReadyURL(raw, label string) (string, error) {
	base, err := url.Parse(raw)
	if err != nil || base.Hostname() == "" || base.User != nil || (base.Scheme != "http" && base.Scheme != "https") {
		return "", &StartError{Err: fmt.Errorf("Axion ready event has an invalid HTTP %s", label)}
	}
	switch base.Hostname() {
	case "0.0.0.0":
		base.Host = net.JoinHostPort("127.0.0.1", base.Port())
	case "::":
		base.Host = net.JoinHostPort("::1", base.Port())
	}
	return strings.TrimRight(base.String(), "/"), nil
}

func parseStartupEvent(line string, driver Driver) (launchResult, bool) {
	var frame struct{ Event string }
	if !strings.HasPrefix(line, "{") || json.Unmarshal([]byte(line), &frame) != nil ||
		(frame.Event != launcherReady && frame.Event != launcherStartupError) {
		return launchResult{}, false
	}
	fail := func(message string) (launchResult, bool) {
		return launchResult{err: &StartError{Err: errors.New(message)}}, true
	}
	var event struct {
		Protocol json.RawMessage `json:"protocol_version"`
		URL      string
		GrpcURL  string `json:"grpc_url"`
		Version  string
		Driver   Driver
		Code     string
		Message  *string
	}
	if json.Unmarshal([]byte(line), &event) != nil {
		return fail("Invalid Axion startup event")
	}
	legacy := frame.Event == launcherReady && event.Protocol == nil
	var protocol int
	if !legacy && (json.Unmarshal(event.Protocol, &protocol) != nil || protocol != launcherProtocolVersion) {
		return fail("Unsupported Axion launcher protocol version")
	}
	if frame.Event == launcherStartupError {
		if event.Code == "" || event.Message == nil {
			return fail("Invalid Axion startup error event")
		}
		return launchResult{err: &StartError{Err: errors.New(*event.Message), Code: event.Code}}, true
	}
	if !legacy && (event.Driver != driver || event.Version == "") {
		return fail("Axion ready event has an unexpected driver or missing version")
	}
	baseURL, err := normalizeReadyURL(event.URL, "URL")
	if err != nil {
		return launchResult{err: err}, true
	}
	var grpcURL string
	if event.GrpcURL != "" {
		grpcURL, err = normalizeReadyURL(event.GrpcURL, "gRPC URL")
		if err != nil {
			return launchResult{err: err}, true
		}
	}
	return launchResult{url: baseURL, grpcURL: grpcURL}, true
}

func readReport(stdout io.Reader, report io.Writer, driver Driver, ready chan<- launchResult) {
	reader := bufio.NewReader(stdout)
	for {
		line, err := reader.ReadString('\n')
		if ready != nil {
			if result, ok := parseStartupEvent(line, driver); ok {
				ready <- result
				ready = nil
				continue
			}
		}
		_, _ = io.WriteString(report, line)
		if err != nil {
			return
		}
	}
}

// Wait returns when the server exits or ctx is cancelled.
func (server *Server) Wait(ctx context.Context) error {
	select {
	case <-server.done:
		return server.exitErr
	case <-ctx.Done():
		return ctx.Err()
	}
}

// Close stops the server by closing stdin and waits for it to exit.
func (server *Server) Close() error {
	server.closeOnce.Do(func() {
		_ = server.stdin.Close()
		timeout := time.NewTimer(launcherShutdownTimeoutMs * time.Millisecond)
		defer timeout.Stop()
		select {
		case <-server.done:
		case <-timeout.C:
			if err := server.process.Kill(); err != nil && !errors.Is(err, os.ErrProcessDone) {
				server.closeErr = err
				return
			}
			<-server.done
		}
	})
	return server.closeErr
}

type logTail []byte

func (tail *logTail) Write(data []byte) (int, error) {
	const limit = 8192
	if len(data) >= limit {
		*tail = append((*tail)[:0], data[len(data)-limit:]...)
	} else {
		*tail = append(*tail, data...)
		if extra := len(*tail) - limit; extra > 0 {
			*tail = (*tail)[:copy(*tail, (*tail)[extra:])]
		}
	}
	return len(data), nil
}
