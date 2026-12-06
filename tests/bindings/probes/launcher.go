package main

import (
	"context"
	"errors"
	"fmt"
	"os"

	"github.com/Yrrrrrf/axion/bindings/go"
)

func main() {
	server, err := axion.Start(context.Background(), axion.Options{
		Driver: axion.MSSQL, DatabaseURL: os.Getenv("DATABASE_URL"),
	})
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
