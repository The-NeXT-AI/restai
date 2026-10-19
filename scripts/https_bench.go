// Local verified-TLS fixture and load generator. Standard library only.
// Build with Go 1.26+ (HTTP2Config). Never disables certificate validation.
package main

import (
	"bufio"
	"bytes"
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/json"
	"encoding/pem"
	"flag"
	"fmt"
	"io"
	"math/big"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
)

var mode = flag.String("mode", "load", "cert, mock or load")
var directory = flag.String("cert-dir", "", "private certificate directory")
var address = flag.String("addr", "127.0.0.1:18881", "TLS listener")
var admin = flag.String("admin", "127.0.0.1:18882", "loopback-only plain HTTP controls")
var cert = flag.String("cert", "", "server certificate")
var key = flag.String("key", "", "server key")
var protocol = flag.String("protocol", "h2", "h1 or h2, server enforced")
var maxStreams = flag.Int("max-streams", 256, "peer HTTP/2 concurrent streams")
var closeConnections = flag.Bool("close", false, "close upstream H1 after every response")
var pace = flag.Duration("pace", 10*time.Millisecond, "paced text event interval")
var headerDelay = flag.Duration("header-delay", 0, "synthetic upstream processing delay, not RTT")
var target = flag.String("url", "", "load target (loopback HTTP gateway)")
var routingModel = flag.String("model", "mock-model", "client-facing routing model; upstream semantics stay mock-model")
var loadCA = flag.String("ca-file", "", "explicit private CA for direct HTTPS equipment control")
var duration = flag.Duration("duration", 3*time.Second, "measurement duration")
var warmup = flag.Duration("warmup", time.Second, "same-client warmup, drained before measurement")
var concurrency = flag.Int("concurrency", 32, "closed-loop workers")
var stream = flag.Bool("stream", false, "stream request")
var tokens = flag.Int("tokens", 32, "expected text deltas")
var samplePath = flag.String("sample-body", "", "save one complete successful measured response after timing")
var preconnect = flag.Int("preconnect", 0, "pre-establish N downstream HTTP TCP sockets at 2ms intervals; once-only, no upstream warmup")
var once = flag.Bool("once", false, "one request per worker, synchronized cold wave")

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
func certificates() {
	if err := os.MkdirAll(*directory, 0700); err != nil {
		panic(err)
	}
	caKey, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	now := time.Now()
	ca := &x509.Certificate{SerialNumber: big.NewInt(1), Subject: pkix.Name{CommonName: "restai isolated benchmark CA"}, NotBefore: now.Add(-time.Hour), NotAfter: now.Add(48 * time.Hour), IsCA: true, BasicConstraintsValid: true, KeyUsage: x509.KeyUsageCertSign | x509.KeyUsageDigitalSignature}
	caDER, err := x509.CreateCertificate(rand.Reader, ca, ca, &caKey.PublicKey, caKey)
	if err != nil {
		panic(err)
	}
	write := func(name, kind string, der []byte) {
		if err := os.WriteFile(filepath.Join(*directory, name), pem.EncodeToMemory(&pem.Block{Type: kind, Bytes: der}), 0600); err != nil {
			panic(err)
		}
	}
	// Use the parsed CA so its generated SubjectKeyId is available when signing
	// leaves; this emits AuthorityKeyId and satisfies strict X.509 verifiers.
	ca, err = x509.ParseCertificate(caDER)
	if err != nil {
		panic(err)
	}
	write("ca.pem", "CERTIFICATE", caDER)
	for i, name := range []string{"server", "wrong-host"} {
		k, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
		leaf := &x509.Certificate{SerialNumber: big.NewInt(int64(i + 2)), Subject: pkix.Name{CommonName: name}, NotBefore: now.Add(-time.Hour), NotAfter: now.Add(24 * time.Hour), KeyUsage: x509.KeyUsageDigitalSignature, ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth}}
		if i == 0 {
			leaf.DNSNames = []string{"localhost"}
			leaf.IPAddresses = []net.IP{net.ParseIP("127.0.0.1")}
		} else {
			leaf.DNSNames = []string{"wrong.invalid"}
		}
		der, e := x509.CreateCertificate(rand.Reader, leaf, ca, &k.PublicKey, caKey)
		if e != nil {
			panic(e)
		}
		pk, e := x509.MarshalPKCS8PrivateKey(k)
		if e != nil {
			panic(e)
		}
		write(name+".pem", "CERTIFICATE", der)
		write(name+"-key.pem", "PRIVATE KEY", pk)
	}
	fmt.Println("generated isolated CA and SAN-verified server certificates")
}

type connectionKey struct{}
type connectionInfo struct {
	once   sync.Once
	active atomic.Int64
}
type counters struct {
	requests, h1, h2, tls13, handshakes, resumed, accepted, live, active, peak, perConnectionPeak, jsonRequests, sseRequests atomic.Int64
}

func (c *counters) snapshot() map[string]int64 {
	return map[string]int64{"requests": c.requests.Load(), "json": c.jsonRequests.Load(), "sse": c.sseRequests.Load(), "per_connection_peak": c.perConnectionPeak.Load(), "h1": c.h1.Load(), "h2": c.h2.Load(), "tls13": c.tls13.Load(), "handshakes": c.handshakes.Load(), "resumed": c.resumed.Load(), "accepted": c.accepted.Load(), "live": c.live.Load(), "active": c.active.Load(), "peak": c.peak.Load()}
}
func mock() {
	c := &counters{}
	type reply struct {
		events []string
		body   []byte
		json   []byte
	}
	fixtures := map[string]reply{}
	for _, group := range []string{"json", "small", "burst", "paced", "long"} {
		n := 32
		if group == "burst" {
			n = 20000
		}
		for _, proto := range []string{"openai", "anthropic"} {
			events := fixture(proto == "anthropic", n)
			var v any
			if proto == "anthropic" {
				v = map[string]any{"id": "msg_bench", "type": "message", "role": "assistant", "model": "mock-model", "content": []any{map[string]any{"type": "text", "text": "hello world"}}, "stop_reason": "end_turn", "stop_sequence": nil, "usage": map[string]int{"input_tokens": 5, "output_tokens": 2}}
			} else {
				v = map[string]any{"id": "chatcmpl_bench", "object": "chat.completion", "created": 1700000000, "model": "mock-model", "choices": []any{map[string]any{"index": 0, "message": map[string]any{"role": "assistant", "content": "hello world"}, "finish_reason": "stop"}}, "usage": map[string]int{"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}}
			}
			fixtures[group+"/"+proto] = reply{events, []byte(strings.Join(events, "")), []byte(j(v))}
		}
	}
	var capture atomic.Bool
	var mu sync.Mutex
	var captured []any
	controls := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case "/stats":
			io.WriteString(w, j(c.snapshot()))
		case "/capture-start":
			mu.Lock()
			captured = nil
			mu.Unlock()
			capture.Store(true)
			io.WriteString(w, "{}")
		case "/capture-stop":
			capture.Store(false)
			mu.Lock()
			io.WriteString(w, j(captured))
			mu.Unlock()
		default:
			io.WriteString(w, "{}")
		}
	})
	controlListener, err := net.Listen("tcp", *admin)
	if err != nil {
		panic(err)
	}
	go http.Serve(controlListener, controls)
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != "POST" {
			http.Error(w, "POST required", 405)
			return
		}
		body, e := io.ReadAll(io.LimitReader(r.Body, 4<<20))
		r.Body.Close()
		if e != nil || !json.Valid(body) {
			http.Error(w, "invalid body", 400)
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
		var request struct {
			Stream bool `json:"stream"`
		}
		json.Unmarshal(body, &request)
		info := r.Context().Value(connectionKey{}).(*connectionInfo)
		info.once.Do(func() {
			c.handshakes.Add(1)
			if r.TLS != nil && r.TLS.DidResume {
				c.resumed.Add(1)
			}
		})
		c.requests.Add(1)
		if request.Stream {
			c.sseRequests.Add(1)
		} else {
			c.jsonRequests.Add(1)
		}
		n := info.active.Add(1)
		defer info.active.Add(-1)
		for old := c.perConnectionPeak.Load(); n > old && !c.perConnectionPeak.CompareAndSwap(old, n); old = c.perConnectionPeak.Load() {
		}
		if r.ProtoMajor == 2 {
			c.h2.Add(1)
		} else {
			c.h1.Add(1)
		}
		if r.TLS != nil && r.TLS.Version == tls.VersionTLS13 {
			c.tls13.Add(1)
		}
		active := c.active.Add(1)
		defer c.active.Add(-1)
		for old := c.peak.Load(); active > old && !c.peak.CompareAndSwap(old, active); old = c.peak.Load() {
		}
		if capture.Load() {
			mu.Lock()
			captured = append(captured, map[string]any{"path": r.URL.Path, "body": json.RawMessage(bytes.Clone(body)), "http_version": r.Proto, "tls_version": r.TLS.Version, "alpn": r.TLS.NegotiatedProtocol})
			mu.Unlock()
		}
		if *closeConnections && r.ProtoMajor == 1 {
			w.Header().Set("Connection", "close")
		}
		if *headerDelay > 0 {
			select {
			case <-time.After(*headerDelay):
			case <-r.Context().Done():
				return
			}
		}
		if !request.Stream {
			w.Header().Set("Content-Type", "application/json")
			w.Header().Set("Content-Length", fmt.Sprint(len(f.json)))
			w.Write(f.json)
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		if parts[0] != "paced" && parts[0] != "long" {
			w.Header().Set("Content-Length", fmt.Sprint(len(f.body)))
			w.Write(f.body)
			return
		}
		fl := w.(http.Flusher)
		for _, ev := range f.events {
			if strings.Contains(ev, `"hello `) {
				select {
				case <-time.After(*pace):
				case <-r.Context().Done():
					return
				}
			}
			if _, e := io.WriteString(w, ev); e != nil {
				return
			}
			if strings.Contains(ev, `"hello `) {
				fl.Flush()
			}
		}
	})
	protocols := new(http.Protocols)
	protocols.SetHTTP1(*protocol == "h1")
	protocols.SetHTTP2(*protocol == "h2")
	server := &http.Server{Handler: handler, Protocols: protocols, HTTP2: &http.HTTP2Config{MaxConcurrentStreams: *maxStreams}, ReadHeaderTimeout: 10 * time.Second, TLSConfig: &tls.Config{MinVersion: tls.VersionTLS12}, ConnContext: func(ctx context.Context, _ net.Conn) context.Context {
		return context.WithValue(ctx, connectionKey{}, &connectionInfo{})
	}, ConnState: func(_ net.Conn, s http.ConnState) {
		switch s {
		case http.StateNew:
			c.accepted.Add(1)
			c.live.Add(1)
		case http.StateClosed, http.StateHijacked:
			c.live.Add(-1)
		}
	}}
	listener, e := net.Listen("tcp", *address)
	if e != nil {
		panic(e)
	}
	fmt.Println("ready", listener.Addr(), "protocol", *protocol, "max-streams", *maxStreams)
	if e = server.ServeTLS(listener, *cert, *key); e != nil {
		panic(e)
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
func cpu() float64 {
	var r syscall.Rusage
	syscall.Getrusage(syscall.RUSAGE_SELF, &r)
	return float64(r.Utime.Sec+r.Stime.Sec) + float64(r.Utime.Usec+r.Stime.Usec)/1e6
}
func loadRequestBody(model string, streaming bool) []byte {
	reqBody := map[string]any{"model": model, "messages": []any{map[string]any{"role": "user", "content": strings.Repeat("x", 256)}}, "max_tokens": 32768, "stream": streaming}
	if streaming {
		reqBody["stream_options"] = map[string]bool{"include_usage": true}
	}
	return []byte(j(reqBody))
}
func load() {
	body := loadRequestBody(*routingModel, *stream)
	tr := &http.Transport{Proxy: nil, MaxIdleConns: *concurrency * 2, MaxIdleConnsPerHost: *concurrency, MaxConnsPerHost: *concurrency, DisableCompression: true, IdleConnTimeout: time.Minute}
	if *loadCA != "" {
		roots, e := x509.SystemCertPool()
		if e != nil {
			roots = x509.NewCertPool()
		}
		pem, e := os.ReadFile(*loadCA)
		if e != nil {
			panic(e)
		}
		if !roots.AppendCertsFromPEM(pem) {
			panic("empty/invalid direct-load CA")
		}
		tr.TLSClientConfig = &tls.Config{RootCAs: roots, MinVersion: tls.VersionTLS12}
		tr.ForceAttemptHTTP2 = true
	}
	var preopened chan net.Conn
	var fallbackDials atomic.Int64
	setupStart := time.Now()
	if *preconnect > 0 {
		if !*once || *warmup != 0 || *preconnect != *concurrency {
			panic("preconnect requires once, zero warmup, N=concurrency")
		}
		u, e := url.Parse(*target)
		if e != nil || u.Scheme != "http" {
			panic("preconnect is only for downstream HTTP gateways")
		}
		preopened = make(chan net.Conn, *preconnect)
		for i := 0; i < *preconnect; i++ {
			c, e := net.DialTimeout("tcp", u.Host, 5*time.Second)
			if e != nil {
				panic(e)
			} // Fail, never retry or discard an unsuccessful setup.
			preopened <- c
			time.Sleep(2 * time.Millisecond)
		}
		tr.DialContext = func(ctx context.Context, network, address string) (net.Conn, error) {
			select {
			case c := <-preopened:
				return c, nil
			default:
				fallbackDials.Add(1)
				return (&net.Dialer{Timeout: 5 * time.Second}).DialContext(ctx, network, address)
			}
		}
		defer func() {
			for len(preopened) > 0 {
				(<-preopened).Close()
			}
		}()
	}
	setupMillis := float64(time.Since(setupStart).Nanoseconds()) / 1e6
	client := &http.Client{Transport: tr, Timeout: 600 * time.Second}
	run := func(d time.Duration, one bool) map[string]any {
		start := make(chan struct{})
		var wg sync.WaitGroup
		var mu sync.Mutex
		var all []sample
		var savedBody []byte
		var saveOnce sync.Once
		var errs []string
		failures := 0
		var deadline time.Time
		for worker := 0; worker < *concurrency; worker++ {
			wg.Add(1)
			go func() {
				defer wg.Done()
				<-start
				var local []sample
				var localErr []string
				bad := 0
				var output bytes.Buffer
				buf := make([]byte, 32768)
				for first := true; (one && first) || (!one && time.Now().Before(deadline)); first = false {
					begin := time.Now()
					req, _ := http.NewRequest("POST", *target, bytes.NewReader(body))
					req.Header.Set("Content-Type", "application/json")
					req.Header.Set("Authorization", "Bearer mock-only")
					response, e := client.Do(req)
					if e != nil {
						bad++
						if len(localErr) < 2 {
							localErr = append(localErr, e.Error())
						}
						continue
					}
					output.Reset()
					ttft := 0.0
					for {
						n, readErr := response.Body.Read(buf)
						if n > 0 {
							output.Write(buf[:n])
							if ttft == 0 && bytes.Contains(output.Bytes(), []byte(`"hello `)) {
								ttft = float64(time.Since(begin).Nanoseconds()) / 1e6
							}
						}
						if readErr != nil {
							if readErr != io.EOF {
								e = readErr
							}
							break
						}
					}
					response.Body.Close()
					payload := output.Bytes()
					lat := float64(time.Since(begin).Nanoseconds()) / 1e6
					valid := e == nil && response.StatusCode == 200
					if *stream {
						valid = valid && bytes.Count(payload, []byte("hello ")) == *tokens && bytes.Contains(payload, []byte("data: [DONE]")) && !bytes.Contains(payload, []byte("event: error"))
					} else {
						valid = valid && json.Valid(payload) && bytes.Contains(payload, []byte("hello world"))
					}
					if !valid {
						bad++
						if len(localErr) < 2 {
							localErr = append(localErr, fmt.Sprintf("status=%d err=%v bytes=%d body=%.250s tail=%.600s", response.StatusCode, e, len(payload), payload, payload[max(0, len(payload)-600):]))
						}
						continue
					}
					if *samplePath != "" {
						saveOnce.Do(func() { savedBody = bytes.Clone(payload) })
					}
					local = append(local, sample{lat, ttft, int64(len(payload))})
				}
				mu.Lock()
				all = append(all, local...)
				failures += bad
				for _, e := range localErr {
					if len(errs) < 5 {
						errs = append(errs, e)
					}
				}
				mu.Unlock()
			}()
		}
		beginCPU := cpu()
		begin := time.Now()
		deadline = begin.Add(d)
		close(start)
		wg.Wait()
		elapsed := time.Since(begin).Seconds()
		usedCPU := cpu() - beginCPU
		if *samplePath != "" && savedBody != nil {
			if e := os.WriteFile(*samplePath, savedBody, 0600); e != nil {
				panic(e)
			}
		}
		lat, first := []float64{}, []float64{}
		var size int64
		for _, s := range all {
			lat = append(lat, s.lat)
			if s.ttft > 0 {
				first = append(first, s.ttft)
			}
			size += s.size
		}
		sort.Float64s(lat)
		sort.Float64s(first)
		return map[string]any{"requests": len(all), "errors": failures, "error_examples": errs, "elapsed_s": elapsed, "rps": float64(len(all)) / elapsed, "latency_p50_ms": percentile(lat, .5), "latency_p95_ms": percentile(lat, .95), "latency_p99_ms": percentile(lat, .99), "text_ttft_p50_ms": percentile(first, .5), "text_ttft_p99_ms": percentile(first, .99), "response_bytes": size, "request_bytes": len(body), "concurrency": *concurrency, "loadgen_cpu_s": usedCPU}
	}
	// Warmup is drained and reported separately. Never retry or discard a failed
	// warmup sample: cold-start reliability is distinct from steady-state timing.
	var warm map[string]any
	if *warmup > 0 {
		warm = run(*warmup, false)
	}
	fmt.Println(j(map[string]any{"warmed": true, "warmup": warm, "preconnected": *preconnect, "preconnect_setup_ms": setupMillis}))
	if _, e := bufio.NewReader(os.Stdin).ReadString('\n'); e != nil {
		panic(e)
	}
	measured := run(*duration, *once)
	if *preconnect > 0 {
		measured["preconnected"] = *preconnect
		measured["preconnect_setup_ms"] = setupMillis
		measured["preconnect_unused"] = len(preopened)
		measured["preconnect_fallback_dials"] = fallbackDials.Load()
	}
	fmt.Println(j(measured))
	tr.CloseIdleConnections()
	if measured["errors"].(int) > 0 || measured["requests"].(int) == 0 {
		os.Exit(2)
	}
}
func main() {
	flag.Parse()
	switch *mode {
	case "cert":
		certificates()
	case "mock":
		mock()
	case "load":
		load()
	default:
		panic("unknown mode")
	}
}
