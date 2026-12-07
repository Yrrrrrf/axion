package main

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"strings"

	"github.com/Yrrrrrf/axion/bindings/go"
)

func run() error {
	options := axion.Options{
		Driver:      axion.Driver(os.Getenv("AXION_TEST_DRIVER")),
		DatabaseURL: os.Getenv("DATABASE_URL"),
		GrpcListen:  "127.0.0.1:0",
		LogFilter:   "warn",
	}
	if options.Driver == axion.SurrealQL {
		options.Namespace, options.Database = os.Getenv("SURREAL_NAMESPACE"), os.Getenv("AHUB_DATABASE")
		options.Settings = map[string]any{
			"exclude_resources": strings.Split(os.Getenv("AXION_TEST_EXCLUDE_RESOURCES"), ","),
		}
	}
	server, err := axion.Start(context.Background(), options)
	if err != nil {
		return err
	}
	defer server.Close()
	if err := json.NewEncoder(os.Stdout).Encode(map[string]string{"url": server.BaseURL, "grpc_url": server.GrpcURL}); err != nil {
		return err
	}
	if _, err := io.Copy(io.Discard, os.Stdin); err != nil {
		return err
	}
	return server.Close()
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
