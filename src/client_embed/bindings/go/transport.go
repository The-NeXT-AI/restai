package clientembed

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"sync"
	"sync/atomic"
)

// Route is explicit host policy. Original credentials are not forwarded.
type Route struct {
	ConfigJSON []byte
	Headers    http.Header
}
type Transport struct {
	Base    http.RoundTripper
	Resolve func(*http.Request) (*Route, error)
	// Nonblocking callback; storage/persistence belongs to the host.
	OnBilling func(json.RawMessage)
}

func (t *Transport) RoundTrip(original *http.Request) (*http.Response, error) {
	base := t.Base
	if base == nil {
		base = http.DefaultTransport
	}
	// A RoundTripper must close the request body even when policy rejects it.
	bodyClosed := false
	closeOriginal := func() {
		if original.Body != nil && !bodyClosed {
			bodyClosed = true
			_ = original.Body.Close()
		}
	}
	if t.Resolve == nil {
		closeOriginal()
		return nil, errors.New("clientembed transport requires Resolve")
	}
	route, err := t.Resolve(original)
	if err != nil {
		closeOriginal()
		return nil, err
	}
	if route == nil {
		return base.RoundTrip(original)
	}
	if original.Method != "POST" {
		closeOriginal()
		return nil, errors.New("mapped LLM request must use POST")
	}
	session, err := New(route.ConfigJSON)
	if err != nil {
		closeOriginal()
		return nil, err
	}
	closeError := func(err error) (*http.Response, error) {
		closeOriginal()
		if original.Context().Err() != nil {
			session.Cancel()
		} else {
			session.Fail()
		}
		t.notify(session)
		session.Close()
		return nil, err
	}
	var policy struct {
		Limits struct {
			Request int64 `json:"max_request_bytes"`
			Chunk   int   `json:"max_chunk_bytes"`
		} `json:"limits"`
	}
	if err = json.Unmarshal(route.ConfigJSON, &policy); err != nil {
		return closeError(err)
	}
	max := policy.Limits.Request
	if max == 0 {
		max = 2 * 1024 * 1024
	}
	var input []byte
	if original.Body != nil {
		input, err = io.ReadAll(io.LimitReader(original.Body, max+1))
		closeOriginal()
		if err != nil {
			return closeError(err)
		}
	}
	if int64(len(input)) > max {
		return closeError(errors.New("request byte limit exceeded"))
	}
	plan, err := session.Prepare(input)
	if err != nil {
		return closeError(err)
	}
	target, err := url.Parse(plan.URL)
	if err != nil {
		return closeError(err)
	}
	request := original.Clone(original.Context())
	request.URL = target
	request.Host = target.Host
	request.RequestURI = ""
	request.Method = plan.Method
	request.Header = make(http.Header)
	for name, value := range plan.Headers {
		request.Header.Set(name, value)
	}
	for name, values := range route.Headers {
		for _, value := range values {
			request.Header.Add(name, value)
		}
	}
	request.Body = io.NopCloser(bytes.NewBufferString(plan.Body))
	request.GetBody = nil
	request.ContentLength = int64(len(plan.Body))
	request.TransferEncoding = nil
	request.Trailer = nil
	response, err := base.RoundTrip(request)
	if err != nil {
		return closeError(err)
	}
	if response.Body == nil {
		response.Body = http.NoBody
	}
	head, err := session.Start(response.StatusCode, response.Header.Get("content-type"))
	if err != nil {
		response.Body.Close()
		return closeError(err)
	}
	var metadata struct {
		Status  int               `json:"status"`
		Headers map[string]string `json:"headers"`
	}
	if err = json.Unmarshal(head, &metadata); err != nil {
		response.Body.Close()
		return closeError(err)
	}
	headers := make(http.Header)
	for name, value := range metadata.Headers {
		headers.Set(name, value)
	}
	for _, name := range []string{"retry-after", "x-request-id"} {
		if value := response.Header.Get(name); value != "" {
			headers.Set(name, value)
		}
	}
	response.Header = headers
	response.StatusCode = metadata.Status
	response.Status = strconv.Itoa(metadata.Status) + " " + http.StatusText(metadata.Status)
	response.ContentLength = -1
	response.TransferEncoding = nil
	response.Trailer = nil
	response.Uncompressed = false
	response.Request = original
	chunkSize := 32 * 1024
	if policy.Limits.Chunk > 0 && policy.Limits.Chunk < chunkSize {
		chunkSize = policy.Limits.Chunk
	}
	response.Body = &convertedBody{chunkSize: chunkSize, source: response.Body, session: session, context: original.Context(), notify: t.notify}
	return response, nil
}
func (t *Transport) notify(session *Session) {
	if t.OnBilling == nil {
		return
	}
	defer func() { _ = recover() }()
	if bill, err := session.Billing(); err == nil {
		t.OnBilling(bill)
	}
}

type convertedBody struct {
	source      io.ReadCloser
	session     *Session
	context     context.Context
	notify      func(*Session)
	pending     []byte
	terminal    error
	done        bool
	sourceError error
	chunkSize   int
	closed      atomic.Bool
	release     sync.Once
}

func (b *convertedBody) cleanup() { b.release.Do(func() { b.source.Close(); b.session.Close() }) }
func (b *convertedBody) Close() error {
	if !b.closed.Swap(true) {
		b.session.Cancel()
		b.notify(b.session)
		b.cleanup()
	}
	return nil
}
func (b *convertedBody) ended(result Result) bool {
	var state struct {
		State string `json:"state"`
	}
	_ = json.Unmarshal(result.Billing, &state)
	return state.State == "completed" || state.State == "failed" || state.State == "cancelled"
}
func (b *convertedBody) Read(output []byte) (int, error) {
	if len(output) == 0 {
		return 0, nil
	}
	for {
		if b.closed.Load() {
			return 0, io.ErrClosedPipe
		}
		if len(b.pending) > 0 {
			n := copy(output, b.pending)
			b.pending = b.pending[n:]
			return n, nil
		}
		if b.done {
			if b.terminal != nil {
				return 0, b.terminal
			}
			return 0, io.EOF
		}
		if err := b.context.Err(); err != nil {
			b.session.Cancel()
			b.notify(b.session)
			b.cleanup()
			b.done = true
			b.terminal = err
			continue
		}
		if b.sourceError != nil {
			if b.sourceError != io.EOF {
				b.session.Fail()
				b.notify(b.session)
				b.cleanup()
				b.done = true
				b.terminal = b.sourceError
				continue
			}
			result, err := b.session.Finish()
			b.notify(b.session)
			b.cleanup()
			b.done = true
			b.terminal = err
			b.pending = result.Data
			continue
		}
		buffer := make([]byte, b.chunkSize)
		n, err := b.source.Read(buffer)
		b.sourceError = err
		if n > 0 {
			result, conversionError := b.session.Push(buffer[:n])
			b.notify(b.session)
			if conversionError != nil {
				b.session.Fail()
				b.notify(b.session)
				b.cleanup()
				b.done = true
				b.terminal = conversionError
				continue
			}
			b.pending = result.Data
			if b.ended(result) {
				b.done = true
				b.cleanup()
			}
		}
	}
}
