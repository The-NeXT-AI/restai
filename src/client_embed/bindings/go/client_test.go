package clientembed

import (
	"encoding/json"
	"testing"
)

func TestNativeConversionAndBilling(t *testing.T) {
	s, err := New([]byte(`{"upstream_protocol":"anthropic","upstream_url":"https://example.test/messages","created_at":123}`))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	plan, err := s.Prepare([]byte(`{"model":"alias","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}`))
	if err != nil {
		t.Fatal(err)
	}
	if plan.Method != "POST" {
		t.Fatal(plan)
	}
	if _, err = s.Start(200, "application/json"); err != nil {
		t.Fatal(err)
	}
	_, err = s.Push([]byte(`{"id":"m","model":"provider","content":[{"type":"text","text":"你好😀"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}`))
	if err != nil {
		t.Fatal(err)
	}
	result, err := s.Finish()
	if err != nil {
		t.Fatal(err)
	}
	var output map[string]any
	if err = json.Unmarshal(result.Data, &output); err != nil {
		t.Fatal(err)
	}
	if output["model"] != "alias" {
		t.Fatal(output)
	}
	var bill struct {
		Usage struct {
			Total string `json:"total_tokens"`
		} `json:"usage"`
	}
	if err = json.Unmarshal(result.Billing, &bill); err != nil {
		t.Fatal(err)
	}
	if bill.Usage.Total != "5" {
		t.Fatal(string(result.Billing))
	}
	s.Close()
	if _, err = s.Billing(); err == nil {
		t.Fatal("closed handle must fail")
	}
}
