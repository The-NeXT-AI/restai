package main

import (
	"encoding/json"
	"strings"
	"testing"
)

func TestFixturesCompleteBothProtocols(t *testing.T) {
	for _, anth := range []bool{false, true} {
		for _, n := range []int{1, 32, 20000} {
			events := fixture(anth, n)
			joined := strings.Join(events, "")
			if strings.Count(joined, "hello ") != n {
				t.Fatalf("wrong text count: anth=%v n=%d", anth, n)
			}
			if anth {
				if !strings.Contains(events[len(events)-1], "message_stop") {
					t.Fatal("missing Anthropic end")
				}
			} else if events[len(events)-1] != "data: [DONE]\n\n" {
				t.Fatal("missing OpenAI end")
			}
			for _, event := range events {
				for _, line := range strings.Split(event, "\n") {
					if strings.HasPrefix(line, "data: ") {
						data := strings.TrimPrefix(line, "data: ")
						if data != "[DONE]" && !json.Valid([]byte(data)) {
							t.Fatalf("invalid event: %s", data)
						}
					}
				}
			}
			if n > 100 && !strings.Contains(joined, "hello 19999. ") {
				t.Fatal("burst should be numbered, not repeated")
			}
		}
	}
}

func TestQuantileUsesSortedSamples(t *testing.T) {
	if percentile(nil, .99) != 0 {
		t.Fatal("empty quantile")
	}
	if percentile([]float64{1, 2, 3, 4, 5}, .5) != 3 {
		t.Fatal("median")
	}
}
