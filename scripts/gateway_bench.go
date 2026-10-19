// Standalone loopback fixture/load generator; no third-party dependencies.
package main

import (
	"bytes"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
)

var mode = flag.String("mode", "load", "mock or load")
var addr = flag.String("addr", "127.0.0.1:18881", "mock address")
var url = flag.String("url", "", "target URL")
var model = flag.String("model", "mock-model", "client model")
var dur = flag.Duration("duration", 2*time.Second, "closed-loop duration")
var conc = flag.Int("concurrency", 1, "connections")
var streaming = flag.Bool("stream", false, "SSE")
var tokens = flag.Int("tokens", 32, "expected text events")
var content = flag.Int("content", 256, "request content bytes")

func j(x any) string             { b, _ := json.Marshal(x); return string(b) }
func oa(v any) string            { return "data: " + j(v) + "\n\n" }
func an(v map[string]any) string { return "event: " + v["type"].(string) + "\ndata: " + j(v) + "\n\n" }
func fixture(anth bool, n int) []string {
	var out []string
	if anth {
		out = append(out, an(map[string]any{"type": "message_start", "message": map[string]any{"id": "msg_bench", "type": "message", "role": "assistant", "model": "mock-model", "content": []any{}, "stop_reason": nil, "usage": map[string]int{"input_tokens": 5, "output_tokens": 0}}}), an(map[string]any{"type": "content_block_start", "index": 0, "content_block": map[string]any{"type": "text", "text": ""}}))
		token := an(map[string]any{"type": "content_block_delta", "index": 0, "delta": map[string]any{"type": "text_delta", "text": "hello "}})
		for i := 0; i < n; i++ {
			piece := token
			if n > 100 {
				piece = strings.Replace(piece, "hello ", fmt.Sprintf("hello %05d. ", i), 1)
			}
			out = append(out, piece)
		}
		out = append(out, an(map[string]any{"type": "content_block_stop", "index": 0}), an(map[string]any{"type": "message_delta", "delta": map[string]any{"stop_reason": "end_turn", "stop_sequence": nil}, "usage": map[string]int{"output_tokens": n}}), an(map[string]any{"type": "message_stop"}))
	} else {
		chunk := func(delta any, finish any) map[string]any {
			return map[string]any{"id": "chatcmpl_bench", "object": "chat.completion.chunk", "created": 1700000000, "model": "mock-model", "choices": []any{map[string]any{"index": 0, "delta": delta, "finish_reason": finish}}}
		}
		out = append(out, oa(chunk(map[string]any{"role": "assistant", "content": ""}, nil)))
		token := oa(chunk(map[string]any{"content": "hello "}, nil))
		for i := 0; i < n; i++ {
			piece := token
			if n > 100 {
				piece = strings.Replace(piece, "hello ", fmt.Sprintf("hello %05d. ", i), 1)
			}
			out = append(out, piece)
		}
		out = append(out, oa(chunk(map[string]any{}, "stop")), oa(map[string]any{"id": "chatcmpl_bench", "object": "chat.completion.chunk", "created": 1700000000, "model": "mock-model", "choices": []any{}, "usage": map[string]int{"prompt_tokens": 5, "completion_tokens": n, "total_tokens": n + 5}}), "data: [DONE]\n\n")
	}
	return out
}
func mock() {
	type reply struct {
		events []string
		burst  []byte
		json   []byte
	}
	type counter struct {
		JSON atomic.Int64
		SSE  atomic.Int64
	}
	counters := map[string]*counter{}
	fixtures := map[string]reply{}
	for _, kind := range []string{"json", "largejson", "small", "burst", "paced", "large"} {
		n := 32
		if kind == "burst" {
			n = 20000
		}
		if kind == "json" || kind == "largejson" {
			n = 2
		}
		for _, proto := range []string{"openai", "anthropic"} {
			anth := proto == "anthropic"
			e := fixture(anth, n)
			if kind == "json" || kind == "largejson" {
				offset := 1
				if anth {
					offset = 2
				}
				e[offset+1] = strings.Replace(e[offset+1], "hello ", "world", 1)
			}
			var v any
			if anth {
				v = map[string]any{"id": "msg_bench", "type": "message", "role": "assistant", "model": "mock-model", "content": []any{map[string]any{"type": "text", "text": "hello world"}}, "stop_reason": "end_turn", "stop_sequence": nil, "usage": map[string]int{"input_tokens": 5, "output_tokens": 2}}
			} else {
				v = map[string]any{"id": "chatcmpl_bench", "object": "chat.completion", "created": 1700000000, "model": "mock-model", "choices": []any{map[string]any{"index": 0, "message": map[string]any{"role": "assistant", "content": "hello world"}, "finish_reason": "stop"}}, "usage": map[string]int{"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}}
			}
			counters[kind+"/"+proto] = &counter{}
			fixtures[kind+"/"+proto] = reply{e, []byte(strings.Join(e, "")), []byte(j(v))}
		}
	}
	var capture atomic.Bool
	var captureMu sync.Mutex
	var captured []map[string]any
	h := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == "GET" {
			if r.URL.Path == "/capture-start" {
				captureMu.Lock()
				captured = nil
				captureMu.Unlock()
				capture.Store(true)
				w.Write([]byte("{}"))
				return
			}
			if r.URL.Path == "/capture-stop" {
				capture.Store(false)
				captureMu.Lock()
				payload := j(captured)
				captureMu.Unlock()
				w.Header().Set("Content-Type", "application/json")
				w.Write([]byte(payload))
				return
			}
			if r.URL.Path == "/stats" {
				stats := map[string]any{}
				for key, c := range counters {
					stats[key] = map[string]int64{"json": c.JSON.Load(), "sse": c.SSE.Load()}
				}
				w.Header().Set("Content-Type", "application/json")
				w.Write([]byte(j(stats)))
				return
			}
			w.Write([]byte("ok"))
			return
		}
		body, err := io.ReadAll(r.Body)
		r.Body.Close()
		if err != nil {
			http.Error(w, "body", 400)
			return
		}
		parts := strings.Split(strings.Trim(r.URL.Path, "/"), "/")
		if len(parts) < 2 {
			http.NotFound(w, r)
			return
		}
		f, ok := fixtures[parts[0]+"/"+parts[1]]
		if !ok {
			http.NotFound(w, r)
			return
		}
		// Every gateway and the direct baseline pay the same upstream validation.
		if !json.Valid(body) {
			http.Error(w, "invalid JSON", 400)
			return
		}
		if capture.Load() {
			captureMu.Lock()
			captured = append(captured, map[string]any{"path": r.URL.Path, "body": json.RawMessage(bytes.Clone(body))})
			captureMu.Unlock()
		}
		stream := bytes.Contains(body, []byte(`"stream":true`)) || bytes.Contains(body, []byte(`"stream": true`))
		c := counters[parts[0]+"/"+parts[1]]
		if stream {
			c.SSE.Add(1)
		} else {
			c.JSON.Add(1)
		}
		w.Header().Set("Content-Type", "application/json")
		if !stream {
			w.Header().Set("Content-Length", strconv.Itoa(len(f.json)))
			w.Write(f.json)
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		if parts[0] != "paced" {
			w.Header().Set("Content-Length", strconv.Itoa(len(f.burst)))
			w.Write(f.burst)
			return
		}
		fl := w.(http.Flusher)
		for _, ev := range f.events {
			if strings.Contains(ev, `"hello "`) {
				time.Sleep(10 * time.Millisecond)
			}
			if _, err := w.Write([]byte(ev)); err != nil {
				return
			}
			fl.Flush()
		}
	})
	ln, err := net.Listen("tcp", *addr)
	if err != nil {
		panic(err)
	}
	fmt.Println("ready", ln.Addr())
	if err = http.Serve(ln, h); err != nil {
		panic(err)
	}
}

type sample struct {
	lat, ttft float64
	size      int64
}

func percentile(a []float64, p float64) float64 {
	if len(a) == 0 {
		return 0
	}
	return a[int(float64(len(a)-1)*p)]
}
func load() {
	requestBody := map[string]any{"model": *model, "messages": []any{map[string]any{"role": "user", "content": strings.Repeat("x", *content)}}, "max_tokens": 32768, "stream": *streaming}
	if *streaming {
		requestBody["stream_options"] = map[string]any{"include_usage": true}
	}
	b := []byte(j(requestBody))
	tr := &http.Transport{Proxy: nil, MaxIdleConns: *conc * 2, MaxIdleConnsPerHost: *conc, MaxConnsPerHost: *conc, DisableCompression: true, IdleConnTimeout: time.Minute}
	cl := &http.Client{Transport: tr, Timeout: 30 * time.Second}
	start := make(chan struct{})
	var wg sync.WaitGroup
	var mu sync.Mutex
	var all []sample
	var errs []string
	bad := 0
	st := time.Now()
	var deadline time.Time
	for worker := 0; worker < *conc; worker++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			<-start
			var local []sample
			var localErr []string
			fail := 0
			var body bytes.Buffer
			buf := make([]byte, 32768)
			for time.Now().Before(deadline) {
				t := time.Now()
				req, _ := http.NewRequest("POST", *url, bytes.NewReader(b))
				req.Header.Set("Content-Type", "application/json")
				req.Header.Set("Authorization", "Bearer mock-only")
				req.Header.Set("User-Agent", "gateway-bench/1")
				res, err := cl.Do(req)
				if err != nil {
					fail++
					if len(localErr) < 2 {
						localErr = append(localErr, err.Error())
					}
					continue
				}
				body.Reset()
				first := 0.0
				for {
					n, e := res.Body.Read(buf)
					if n > 0 {
						body.Write(buf[:n])
						if first == 0 && bytes.Contains(body.Bytes(), []byte(`"hello `)) {
							first = float64(time.Since(t).Nanoseconds()) / 1e6
						}
					}
					if e != nil {
						if e != io.EOF {
							err = e
						}
						break
					}
				}
				res.Body.Close()
				out := body.Bytes()
				lat := float64(time.Since(t).Nanoseconds()) / 1e6
				valid := err == nil && res.StatusCode == 200
				if *streaming {
					valid = valid && bytes.Count(out, []byte("hello ")) == *tokens && bytes.Contains(out, []byte("data: [DONE]")) && !bytes.Contains(out, []byte("event: error"))
				} else {
					valid = valid && json.Valid(out) && bytes.Contains(out, []byte("hello world"))
				}
				if !valid {
					fail++
					if len(localErr) < 2 {
						localErr = append(localErr, fmt.Sprintf("status=%d err=%v bytes=%d hello_count=%d body=%.350s", res.StatusCode, err, len(out), bytes.Count(out, []byte("hello ")), out))
					}
					continue
				}
				local = append(local, sample{lat, first, int64(len(out))})
			}
			mu.Lock()
			all = append(all, local...)
			bad += fail
			for _, e := range localErr {
				if len(errs) < 5 {
					errs = append(errs, e)
				}
			}
			mu.Unlock()
		}()
	}
	st = time.Now()
	deadline = st.Add(*dur)
	close(start)
	wg.Wait()
	elapsed := time.Since(st).Seconds()
	tr.CloseIdleConnections()
	lat := make([]float64, 0, len(all))
	first := make([]float64, 0, len(all))
	var total int64
	for _, s := range all {
		lat = append(lat, s.lat)
		if s.ttft > 0 {
			first = append(first, s.ttft)
		}
		total += s.size
	}
	sort.Float64s(lat)
	sort.Float64s(first)
	result := map[string]any{"requests": len(all), "errors": bad, "error_examples": errs, "elapsed_s": elapsed, "rps": float64(len(all)) / elapsed, "latency_p50_ms": percentile(lat, .5), "latency_p95_ms": percentile(lat, .95), "latency_p99_ms": percentile(lat, .99), "text_ttft_p50_ms": percentile(first, .5), "text_ttft_p99_ms": percentile(first, .99), "response_bytes": total, "request_bytes": len(b), "concurrency": *conc, "url": *url, "model": *model}
	var cpu syscall.Rusage
	syscall.Getrusage(syscall.RUSAGE_SELF, &cpu)
	result["loadgen_cpu_s_including_startup"] = float64(cpu.Utime.Sec+cpu.Stime.Sec) + float64(cpu.Utime.Usec+cpu.Stime.Usec)/1e6
	fmt.Println(j(result))
	if bad > 0 || len(all) == 0 {
		os.Exit(2)
	}
}
func main() {
	flag.Parse()
	if *mode == "mock" {
		mock()
	} else {
		load()
	}
}
