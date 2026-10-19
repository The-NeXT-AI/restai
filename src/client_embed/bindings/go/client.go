// Package clientembed exposes the pure client codec through the stable C ABI.
// The host owns HTTP, credential injection and cancellation. No network occurs here.
package clientembed

/*
#cgo CFLAGS: -I${SRCDIR}/../../ffi/include
#cgo darwin LDFLAGS: -L${SRCDIR}/../../../../target/debug -lrestai_client_embed_ffi -Wl,-rpath,${SRCDIR}/../../../../target/debug
#cgo linux LDFLAGS: -L${SRCDIR}/../../../../target/debug -lrestai_client_embed_ffi -Wl,-rpath,${SRCDIR}/../../../../target/debug
#include <stdlib.h>
#include "restai_client_embed.h"
*/
import "C"
import (
	"encoding/json"
	"errors"
	"sync"
	"unsafe"
)

type Session struct {
	mu     sync.Mutex
	handle uint64
}
type Result struct {
	Data    []byte
	Billing json.RawMessage
}
type PreparedRequest struct {
	Method  string            `json:"method"`
	URL     string            `json:"url"`
	Headers map[string]string `json:"headers"`
	Body    string            `json:"body"`
	Stream  bool              `json:"stream"`
}

func unpack(buffer C.RestaiClientBuffer) (json.RawMessage, error) {
	defer C.restai_client_buffer_free(buffer)
	if buffer.len > 64*1024*1024 {
		return nil, errors.New("FFI output exceeds host limit")
	}
	bytes := C.GoBytes(unsafe.Pointer(buffer.data), C.int(buffer.len))
	var envelope struct {
		OK    bool            `json:"ok"`
		Value json.RawMessage `json:"value"`
		Error string          `json:"error"`
	}
	if err := json.Unmarshal(bytes, &envelope); err != nil {
		return nil, err
	}
	if !envelope.OK {
		return nil, errors.New(envelope.Error)
	}
	return envelope.Value, nil
}
func New(configJSON []byte) (*Session, error) {
	input := C.CBytes(configJSON)
	defer C.free(input)
	value, err := unpack(C.restai_client_new((*C.uint8_t)(input), C.size_t(len(configJSON))))
	if err != nil {
		return nil, err
	}
	var result struct {
		Handle uint64 `json:"handle"`
	}
	if err = json.Unmarshal(value, &result); err != nil {
		return nil, err
	}
	return &Session{handle: result.Handle}, nil
}
func (s *Session) Call(operation uint32, input []byte) (json.RawMessage, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.handle == 0 {
		return nil, errors.New("session closed")
	}
	bytes := C.CBytes(input)
	defer C.free(bytes)
	return unpack(C.restai_client_call(C.uint64_t(s.handle), C.uint32_t(operation), (*C.uint8_t)(bytes), C.size_t(len(input))))
}
func (s *Session) Prepare(body []byte) (PreparedRequest, error) {
	value, err := s.Call(1, body)
	var result PreparedRequest
	if err == nil {
		err = json.Unmarshal(value, &result)
	}
	return result, err
}
func (s *Session) Start(status int, contentType string) (json.RawMessage, error) {
	input, err := json.Marshal(map[string]any{"status": status, "content_type": contentType})
	if err != nil {
		return nil, err
	}
	return s.Call(2, input)
}
func (s *Session) Push(chunk []byte) (Result, error) { return s.output(3, chunk) }
func (s *Session) Finish() (Result, error)           { return s.output(4, nil) }
func (s *Session) output(op uint32, input []byte) (Result, error) {
	value, err := s.Call(op, input)
	var out struct {
		Data    []uint8         `json:"data"`
		Billing json.RawMessage `json:"billing"`
	}
	if err == nil {
		err = json.Unmarshal(value, &out)
	}
	return Result{Data: out.Data, Billing: out.Billing}, err
}
func (s *Session) Cancel() (json.RawMessage, error)  { return s.Call(5, nil) }
func (s *Session) Billing() (json.RawMessage, error) { return s.Call(6, nil) }
func (s *Session) Fail() (json.RawMessage, error)    { return s.Call(7, nil) }
func (s *Session) Close() {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.handle != 0 {
		C.restai_client_close(C.uint64_t(s.handle))
		s.handle = 0
	}
}
