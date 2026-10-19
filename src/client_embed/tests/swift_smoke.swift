import Foundation
@main struct Smoke {
 static func main() throws {
  let session = try RestaiClientSession(configJSON:Data(#"{"upstream_protocol":"anthropic","upstream_url":"https://example.test/api"}"#.utf8))
  _ = try session.call(1,Data(#"{"model":"alias","max_tokens":32,"messages":[{"role":"user","content":"hello"}]}"#.utf8))
  _ = try session.call(2,Data(#"{"status":200,"content_type":"application/json"}"#.utf8))
  _ = try session.call(3,Data(#"{"id":"m","model":"provider","content":[{"type":"text","text":"你好😀"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}"#.utf8))
  let output = try session.call(4) as! [String:Any]
  let billing = output["billing"] as! [String:Any]
  let usage = billing["usage"] as! [String:Any]
  precondition(usage["total_tokens"] as? String == "5")
  session.close(); print("Swift native conversion/billing passed")
 }
}
