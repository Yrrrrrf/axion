package axion

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strings"
)

// HTTPError carries the status and the error envelope returned by Axion.
type HTTPError struct {
	Status int
	Code   string
	Detail json.RawMessage
}

func (e *HTTPError) Error() string {
	return fmt.Sprintf("Axion request failed with status %d: %s", e.Status, e.Detail)
}

// Request sends a JSON request and decodes the response into output.
// A nil input omits the request body. A nil output discards the response body.
func (server *Server) Request(ctx context.Context, method, path string, input, output any) error {
	var body io.Reader
	if input != nil {
		data, err := json.Marshal(input)
		if err != nil {
			return err
		}
		body = bytes.NewReader(data)
	}
	req, err := http.NewRequestWithContext(ctx, method, server.BaseURL+"/"+strings.TrimLeft(path, "/"), body)
	if err != nil {
		return err
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	response, err := server.Client.Do(req)
	if err != nil {
		return err
	}
	defer response.Body.Close()
	if response.StatusCode < 200 || response.StatusCode >= 300 {
		data, err := io.ReadAll(response.Body)
		if err != nil {
			return err
		}
		var envelope struct {
			Code   string
			Detail json.RawMessage
		}
		if json.Unmarshal(data, &envelope) != nil {
			envelope.Code = ""
			envelope.Detail = nil
		}
		if envelope.Detail == nil {
			envelope.Detail, _ = json.Marshal(string(data))
		}
		return &HTTPError{Status: response.StatusCode, Code: envelope.Code, Detail: envelope.Detail}
	}
	if output == nil || response.StatusCode == http.StatusNoContent {
		_, err := io.Copy(io.Discard, response.Body)
		return err
	}
	return json.NewDecoder(response.Body).Decode(output)
}
