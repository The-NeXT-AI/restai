package main

import (
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestPrivateCAVerifiesSANButNotWrongHostname(t *testing.T) {
	old := *directory
	*directory = t.TempDir()
	defer func() { *directory = old }()
	certificates()
	decode := func(name string) *x509.Certificate {
		data, err := os.ReadFile(filepath.Join(*directory, name))
		if err != nil {
			t.Fatal(err)
		}
		block, _ := pem.Decode(data)
		if block == nil {
			t.Fatal("missing PEM")
		}
		cert, err := x509.ParseCertificate(block.Bytes)
		if err != nil {
			t.Fatal(err)
		}
		return cert
	}
	roots := x509.NewCertPool()
	roots.AddCert(decode("ca.pem"))
	if len(decode("server.pem").AuthorityKeyId) == 0 {
		t.Fatal("missing authority key identifier")
	}
	for _, name := range []string{"localhost", "127.0.0.1"} {
		if _, err := decode("server.pem").Verify(x509.VerifyOptions{Roots: roots, DNSName: name}); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := decode("wrong-host.pem").Verify(x509.VerifyOptions{Roots: roots, DNSName: "127.0.0.1"}); err == nil {
		t.Fatal("wrong SAN accepted")
	}
	if _, err := decode("server.pem").Verify(x509.VerifyOptions{Roots: x509.NewCertPool(), DNSName: "localhost"}); err == nil {
		t.Fatal("untrusted CA accepted")
	}
	for _, name := range []string{"server-key.pem", "wrong-host-key.pem"} {
		info, err := os.Stat(filepath.Join(*directory, name))
		if err != nil {
			t.Fatal(err)
		}
		if info.Mode().Perm()&0077 != 0 {
			t.Fatal("private test key is world/group accessible")
		}
	}
}

func TestFixturesRetainOrderedTextUsageAndTerminalMarkers(t *testing.T) {
	for _, anth := range []bool{false, true} {
		for _, n := range []int{32, 20000} {
			body := strings.Join(fixture(anth, n), "")
			if strings.Count(body, "hello ") != n {
				t.Fatal("lost text events")
			}
			terminal := "data: [DONE]"
			if anth {
				terminal = "event: message_stop"
			}
			if !strings.Contains(body, terminal) || !strings.Contains(body, "output_tokens") && !strings.Contains(body, "completion_tokens") {
				t.Fatal("lost finish/usage")
			}
			if n > 100 {
				offset := 0
				for i := 0; i < n; i++ {
					token := fmt.Sprintf("hello %05d. ", i)
					index := strings.Index(body[offset:], token)
					if index < 0 {
						t.Fatal("text order changed")
					}
					offset += index + len(token)
				}
			}
		}
	}
}

func TestLoadRequestRetainsSemanticsWithRoutingNamespace(t *testing.T) {
	for _, name := range []string{"mock-model", "tensorzero::model_name::mock-model", "anthropic/mock-model"} {
		var body map[string]any
		if e := json.Unmarshal(loadRequestBody(name, true), &body); e != nil {
			t.Fatal(e)
		}
		if body["model"] != name || body["stream"] != true || body["max_tokens"] != float64(32768) {
			t.Fatal(body)
		}
		if body["stream_options"].(map[string]any)["include_usage"] != true {
			t.Fatal(body)
		}
		messages := body["messages"].([]any)
		if len(messages) != 1 || messages[0].(map[string]any)["content"] != strings.Repeat("x", 256) {
			t.Fatal(body)
		}
	}
}
