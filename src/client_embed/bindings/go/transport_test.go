package clientembed

import (
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestRoundTripperOwnsNetworkAndDoesNotForwardOriginalCredentials(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "" || r.Header.Get("Cookie") != "" {
			t.Error("client credentials leaked")
		}
		if r.Header.Get("X-Api-Key") != "host-key" {
			t.Error("missing explicit credential")
		}
		data, _ := io.ReadAll(r.Body)
		var body map[string]any
		if json.Unmarshal(data, &body) != nil || body["max_tokens"] != float64(32) {
			t.Error(string(data))
		}
		w.Header().Set("Content-Type", "application/json")
		io.WriteString(w, `{"id":"m","model":"provider","content":[{"type":"text","text":"你好😀"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}`)
	}))
	defer server.Close()
	config, _ := json.Marshal(map[string]any{"upstream_url": server.URL, "upstream_protocol": "anthropic", "allow_http": true})
	var last json.RawMessage
	client := http.Client{Transport: &Transport{Resolve: func(*http.Request) (*Route, error) {
		return &Route{ConfigJSON: config, Headers: http.Header{"X-Api-Key": []string{"host-key"}}}, nil
	}, OnBilling: func(b json.RawMessage) { last = b }}}
	request, _ := http.NewRequest("POST", "https://client.test/chat", strings.NewReader(`{"model":"alias","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}`))
	request.Header.Set("Authorization", "Bearer private")
	request.Header.Set("Cookie", "secret")
	response, err := client.Do(request)
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	data, err := io.ReadAll(response.Body)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(data), "你好😀") {
		t.Fatal(string(data))
	}
	if !strings.Contains(string(last), `"total_tokens":"5"`) {
		t.Fatal(string(last))
	}
}

type roundTripperFunc func(*http.Request) (*http.Response, error)

func (f roundTripperFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

type observedBody struct {
	io.Reader
	reads, closes int
}

func (b *observedBody) Read(p []byte) (int, error) { b.reads++; return b.Reader.Read(p) }
func (b *observedBody) Close() error               { b.closes++; return nil }

func TestStreamIsPullDrivenAndClosePreservesPartialBilling(t *testing.T) {
	wire := "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"p\",\"usage\":{\"input_tokens\":3,\"output_tokens\":0}}}\n\n"
	source := &observedBody{Reader: strings.NewReader(wire)}
	config := []byte(`{"upstream_protocol":"anthropic","upstream_url":"https://provider.test/messages","limits":{"max_chunk_bytes":7}}`)
	var last json.RawMessage
	transport := &Transport{
		Resolve: func(*http.Request) (*Route, error) { return &Route{ConfigJSON: config}, nil },
		Base: roundTripperFunc(func(r *http.Request) (*http.Response, error) {
			defer r.Body.Close()
			if len(r.Trailer) != 0 {
				t.Error("original trailers leaked")
			}
			return &http.Response{StatusCode: 200, Header: http.Header{"Content-Type": []string{"text/event-stream"}}, Body: source}, nil
		}),
		OnBilling: func(b json.RawMessage) { last = b },
	}
	request, _ := http.NewRequest("POST", "https://client.test/chat", strings.NewReader(`{"model":"alias","max_tokens":32,"stream":true,"messages":[{"role":"user","content":"hi"}]}`))
	request.Trailer = http.Header{"Authorization": []string{"private-trailer"}}
	response, err := transport.RoundTrip(request)
	if err != nil {
		t.Fatal(err)
	}
	if source.reads != 0 {
		t.Fatal("eager upstream read")
	}
	buffer := make([]byte, 1024)
	if n, err := response.Body.Read(buffer); n == 0 || err != nil {
		t.Fatalf("no converted stream: %d %v", n, err)
	}
	if err = response.Body.Close(); err != nil {
		t.Fatal(err)
	}
	if source.closes != 1 {
		t.Fatalf("closed %d times", source.closes)
	}
	var snapshot struct {
		State string
		Usage struct {
			Input string `json:"input_tokens"`
		}
	}
	if err = json.Unmarshal(last, &snapshot); err != nil {
		t.Fatal(err)
	}
	if snapshot.State != "cancelled" || snapshot.Usage.Input != "3" {
		t.Fatal(string(last))
	}
}

func TestPolicyErrorsCloseTheOwnedRequestBody(t *testing.T) {
	for name, transport := range map[string]*Transport{
		"no resolver": {},
		"bad config":  {Resolve: func(*http.Request) (*Route, error) { return &Route{ConfigJSON: []byte(`{}`)}, nil }},
	} {
		t.Run(name, func(t *testing.T) {
			body := &observedBody{Reader: strings.NewReader("body")}
			request, _ := http.NewRequest("POST", "https://client.test/chat", body)
			if _, err := transport.RoundTrip(request); err == nil {
				t.Fatal("expected policy error")
			}
			if body.closes != 1 {
				t.Fatalf("request closed %d times", body.closes)
			}
		})
	}
}
