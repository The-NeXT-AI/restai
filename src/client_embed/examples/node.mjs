// Run after scripts/build.sh. No network or real provider charges.
import { createRequire } from "node:module";
import { createFetch, BillingLedger } from "../bindings/js/index.mjs";
const { ClientSession } = createRequire(import.meta.url)("../../../target/client_embed/node/restai_client_embed.js");
const ledger = new BillingLedger();
const fetch = createFetch({
  ClientSession,
  resolve: request => new URL(request.url).host === "client.example" ? {
    config: { upstream_protocol: "anthropic", upstream_url: "https://provider.example/v1/messages" },
  } : null,
  fetch: async (_url, init) => {
    console.log("Prepared host request:", JSON.parse(init.body));
    return new Response(JSON.stringify({ id: "mock", model: "provider", content: [{ type: "text", text: "你好，client_embed 😀" }],
      stop_reason: "end_turn", usage: { input_tokens: 3, output_tokens: 2 } }),
      { headers: { "content-type": "application/json" } });
  },
  onBilling: snapshot => ledger.record(snapshot),
});
const response = await fetch("https://client.example/v1/chat/completions", {
  method: "POST", body: JSON.stringify({ model: "alias", max_tokens: 32, messages: [{ role: "user", content: "hi" }] }),
});
console.log("Converted response:", await response.json());
console.log("Local billing:", ledger.snapshots());
