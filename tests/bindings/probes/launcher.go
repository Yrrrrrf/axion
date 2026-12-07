package main

import (
	"context"
	"errors"
	"fmt"
	"os"

	"github.com/Yrrrrrf/axion/bindings/go"
)

func main() {
	options := axion.Options{
		Driver: axion.MSSQL, DatabaseURL: os.Getenv("DATABASE_URL"),
	}
	if os.Getenv("AXION_TEST_CASE") == "surreal" {
		options.Driver = axion.SurrealQL
		options.Namespace = "test_ns"
		options.Database = "test_db"
	}
	server, err := axion.Start(context.Background(), options)
	if err == nil {
		fmt.Println(server.BaseURL)
		err = server.Close()
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		var startup *axion.StartError
		if errors.As(err, &startup) {
			fmt.Fprintf(os.Stderr, "occupied=%t\n", startup.AddressInUse())
		}
		os.Exit(1)
	}
}
