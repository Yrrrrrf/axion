// Full Axion CLI example for PostgreSQL and SQL Server.
package main

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"net"
	"net/url"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"syscall"

	"github.com/Yrrrrrf/axion/bindings/go"
)

const help = `Usage: full [ENV_FILE] [OPTIONS]

Options:
  --env-file <PATH>   Load database config from a .env file
  --driver <NAME>     postgres or mssql (default: AXION_DRIVER or postgres)
  --schemas <CSV>     Comma-separated schemas (default: all non-system schemas)
  --listen <ADDR>     Bind address (default: 127.0.0.1:8000, falls back to :3000)
  --scalar-only       Mount only Scalar docs (/scalar + /openapi.json)
  --no-docs           Disable all documentation endpoints
  --full              List every column and route, however many tables there are
  -q, --summary-only  Print only the schema summary table (skip column/route details)
  -h, --help          Show this help message`

type arguments struct {
	envFile, driver, docs string
	schemas, listen       *string
	full, summary, help   bool
}

func parseArgs(args []string) (arguments, error) {
	var parsed arguments
	for len(args) != 0 {
		arg := args[0]
		args = args[1:]
		switch arg {
		case "-h", "--help":
			parsed.help = true
			return parsed, nil
		case "-e", "--env-file", "--driver", "-s", "--schemas", "-l", "--listen":
			if len(args) == 0 {
				return parsed, fmt.Errorf("%s requires a value", arg)
			}
			value := args[0]
			args = args[1:]
			switch arg {
			case "-e", "--env-file":
				if parsed.envFile != "" {
					return parsed, errors.New("provide a single .env file")
				}
				parsed.envFile = value
			case "--driver":
				parsed.driver = value
			case "-s", "--schemas":
				parsed.schemas = &value
			case "-l", "--listen":
				parsed.listen = &value
			}
		case "--scalar-only":
			parsed.docs = "scalar"
		case "--no-docs":
			parsed.docs = "none"
		case "--full":
			parsed.full = true
		case "-q", "--summary-only":
			parsed.summary = true
		default:
			if strings.HasPrefix(arg, "-") || parsed.envFile != "" {
				return parsed, fmt.Errorf("unknown argument: %s (try --help)", arg)
			}
			parsed.envFile = arg
		}
	}
	return parsed, nil
}

func env(names ...string) string {
	for _, name := range names {
		if value := strings.TrimSpace(os.Getenv(name)); value != "" {
			return value
		}
	}
	return ""
}

func fallback(value, defaultValue string) string {
	if value == "" {
		return defaultValue
	}
	return value
}

func dotenvPath() (string, error) {
	directory, err := os.Getwd()
	if err != nil {
		return "", err
	}
	for {
		candidate := filepath.Join(directory, ".env")
		if _, err := os.Stat(candidate); err == nil {
			return candidate, nil
		} else if !errors.Is(err, os.ErrNotExist) {
			return "", err
		}
		parent := filepath.Dir(directory)
		if parent == directory {
			return "", nil
		}
		directory = parent
	}
}

func loadEnvFile(path string) error {
	named := path != ""
	if !named {
		var err error
		path, err = dotenvPath()
		if err != nil || path == "" {
			return err
		}
	}
	file, err := os.Open(path)
	if err != nil {
		return err
	}
	defer file.Close()
	scanner := bufio.NewScanner(file)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if strings.HasPrefix(line, "#") {
			continue
		}
		key, value, found := strings.Cut(strings.TrimPrefix(line, "export "), "=")
		key, value = strings.TrimSpace(key), strings.TrimSpace(value)
		if !found || key == "" {
			continue
		}
		if len(value) >= 2 && (value[0] == '\'' || value[0] == '"') && value[0] == value[len(value)-1] {
			value = value[1 : len(value)-1]
		} else if prefix, _, found := strings.Cut(value, " #"); found {
			value = strings.TrimSpace(prefix)
		}
		if _, exists := os.LookupEnv(key); named || !exists {
			if err := os.Setenv(key, value); err != nil {
				return fmt.Errorf("set environment variable %q: %w", key, err)
			}
		}
	}
	if err := scanner.Err(); err != nil {
		return err
	}
	fmt.Printf("Loaded environment from %s\n", path)
	return nil
}

func databaseHost(driver axion.Driver, host string) string {
	switch host {
	case "":
		return "localhost"
	case "db", string(driver), "host.docker.internal", "host.containers.internal":
		fmt.Fprintf(os.Stderr, "DB_HOST='%s' is a container hostname; connecting to 'localhost' instead\n", host)
		return "localhost"
	}
	return host
}

func databaseURL(driver axion.Driver) (string, error) {
	if direct := env("DATABASE_URL"); direct != "" {
		return direct, nil
	}
	if driver == axion.MSSQL {
		if direct := env("MSSQL_URL"); direct != "" {
			return direct, nil
		}
		user, database := env("DB_USER"), env("DB_NAME")
		if user == "" || database == "" {
			return "", errors.New("missing DATABASE_URL or DB_USER and DB_NAME")
		}
		server := env("DB_SERVER")
		if server == "" {
			server = databaseHost(driver, env("DB_HOST")) + "," + fallback(env("DB_PORT"), "1433")
		}
		quote := func(value string) string { return `"` + strings.ReplaceAll(value, `"`, `""`) + `"` }
		return fmt.Sprintf("Server=%s;Database=%s;User Id=%s;Password=%s;Encrypt=%s;TrustServerCertificate=%s",
			server, quote(database), quote(user), quote(env("DB_PASSWORD")),
			fallback(env("DB_ENCRYPT"), "true"), fallback(env("DB_TRUST_CERTIFICATE"), "false")), nil
	}
	user := env("DB_OWNER_ADMIN", "POSTGRES_USER", "DB_USER")
	database := env("DB_NAME", "POSTGRES_DB")
	if user == "" || database == "" {
		return "", errors.New("missing DATABASE_URL or PostgreSQL user and database name")
	}
	auth := url.User(user)
	if password := env("DB_OWNER_PWORD", "POSTGRES_PASSWORD", "DB_PASSWORD"); password != "" {
		auth = url.UserPassword(user, password)
	}
	host := databaseHost(driver, env("DB_HOST", "POSTGRES_HOST"))
	port := fallback(env("DB_PORT", "POSTGRES_PORT"), "5432")
	dsn := url.URL{
		Scheme: "postgresql", User: auth, Host: net.JoinHostPort(strings.Trim(host, "[]"), port),
		Path: "/" + database, RawPath: "/" + url.PathEscape(database),
	}
	return dsn.String(), nil
}

func run(ctx context.Context, args []string) error {
	logFilter := fallback(env("RUST_LOG"), "info,tower_http=info")
	parsed, err := parseArgs(args)
	if err != nil {
		return err
	}
	if parsed.help {
		fmt.Println(help)
		return nil
	}
	if err := loadEnvFile(parsed.envFile); err != nil {
		return err
	}
	driver := axion.Driver(fallback(parsed.driver, fallback(env("AXION_DRIVER"), "postgres")))
	if driver != axion.Postgres && driver != axion.MSSQL {
		return fmt.Errorf("unknown driver: %s", driver)
	}
	database, err := databaseURL(driver)
	if err != nil {
		return err
	}
	rawSchemas := env("AXION_SCHEMAS")
	if parsed.schemas != nil {
		rawSchemas = *parsed.schemas
	}
	var schemas []string
	for _, schema := range strings.Split(rawSchemas, ",") {
		if schema = strings.TrimSpace(schema); schema != "" {
			schemas = append(schemas, schema)
		}
	}
	if len(schemas) == 0 {
		name := "PostgreSQL"
		if driver == axion.MSSQL {
			name = "SQL Server"
		}
		fmt.Printf("No AXION_SCHEMAS specified; discovering all non-system %s schemas\n", name)
	} else {
		fmt.Printf("Discovering schemas: %s\n", strings.Join(schemas, ", "))
	}

	settings := map[string]any{"cors": true, "full_report": parsed.full}
	if parsed.docs != "" {
		scalar := parsed.docs == "scalar"
		settings["docs"] = map[string]bool{
			"openapi": scalar, "scalar": scalar, "swagger": false, "redoc": false, "studio": false,
		}
	}
	serve := func(address string) error {
		server, err := axion.Start(ctx, axion.Options{
			Driver: driver, DatabaseURL: database, Schemas: schemas, Listen: address,
			Settings: settings, Details: !parsed.summary, Summary: true, LogFilter: logFilter,
		})
		if err != nil {
			return err
		}
		err = server.Wait(ctx)
		if ctx.Err() != nil {
			err = nil
		}
		return errors.Join(err, server.Close())
	}
	if parsed.listen != nil {
		return serve(*parsed.listen)
	}
	if address := env("AXION_LISTEN"); address != "" {
		return serve(address)
	}
	err = serve("127.0.0.1:8000")
	var startError *axion.StartError
	if errors.As(err, &startError) && startError.AddressInUse() {
		fmt.Fprintln(os.Stderr, "127.0.0.1:8000 is already in use; falling back to 127.0.0.1:3000")
		return serve("127.0.0.1:3000")
	}
	return err
}

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := run(ctx, os.Args[1:]); err != nil && !errors.Is(err, context.Canceled) {
		fmt.Fprintln(os.Stderr, "Error:", err)
		os.Exit(1)
	}
}
