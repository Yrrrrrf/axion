// Package axion starts the Axion database API as a child process.
package axion

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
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
	Postgres Driver = "postgres"
	MSSQL    Driver = "mssql"
)

// Options configures the server and its startup report.
type Options struct {
	Driver      Driver
	DatabaseURL string
	Schemas     []string
	Listen      string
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
	message := strings.ToLower(e.Stderr)
	return strings.Contains(message, "address already in use") || strings.Contains(message, "eaddrinuse")
}

// Server is a running Axion process. Close releases its resources and waits for it to exit.
type Server struct {
	BaseURL string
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

// Start waits for Axion to report readiness. The context bounds startup.
// The returned server remains active until Close is called or the child exits.
func Start(ctx context.Context, options Options) (*Server, error) {
	ctx, cancel := context.WithTimeout(ctx, time.Minute)
	defer cancel()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if strings.TrimSpace(options.DatabaseURL) == "" {
		return nil, errors.New("Axion requires a database URL")
	}
	if options.Listen == "" {
		options.Listen = "127.0.0.1:0"
	}
	if options.LogFilter == "" {
		options.LogFilter = "warn"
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
	config, err := json.Marshal(map[string]any{
		"server": map[string]any{"bind": options.Listen},
		"database": map[string]any{
			"driver": options.Driver, "url_env": "AXION_DATABASE_URL", "schemas": options.Schemas,
		},
		"api": options.Settings,
	})
	if err != nil {
		return nil, err
	}
	configPath := filepath.Join(directory, "server.json")
	if err := os.WriteFile(configPath, config, 0o600); err != nil {
		return nil, err
	}
	args := []string{
		"serve", "--config", configPath, "--ready-json", "--exit-on-stdin-close",
		"--types", "go", "--log-level", options.LogFilter,
	}
	if options.Details {
		args = append(args, "--details")
	}
	if options.Summary {
		args = append(args, "--summary")
	}

	cmd := exec.Command(path, args...)
	cmd.Env = append(os.Environ(), "AXION_DATABASE_URL="+options.DatabaseURL)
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
	ready := make(chan string, 1)
	go func() {
		readReport(stdout, options.Stdout, ready)
		server.exitErr = cmd.Wait()
		_ = os.RemoveAll(directory)
		close(server.done)
	}()
	select {
	case url := <-ready:
		if err := ctx.Err(); err != nil {
			_ = server.Close()
			return nil, err
		}
		server.BaseURL = url
		return server, nil
	case <-server.done:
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

func readReport(stdout io.Reader, report io.Writer, ready chan<- string) {
	reader := bufio.NewReader(stdout)
	for {
		line, err := reader.ReadString('\n')
		if ready != nil && strings.HasPrefix(line, "{") {
			var event struct{ Event, URL string }
			if json.Unmarshal([]byte(line), &event) == nil && event.Event == "ready" && event.URL != "" {
				ready <- event.URL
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
		timeout := time.NewTimer(6 * time.Second)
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
