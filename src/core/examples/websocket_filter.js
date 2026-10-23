// WS-only module: no HTTP on_request/on_response or SSE on_event hooks.
// Each connection owns its VM + state; credentials are never passed in info.
export const hooks = {
    on_ws_open(info, state) {
        state.model = info.model;
        state.client_messages = 0;
        state.upstream_messages = 0;
    },
    on_ws_message({direction, message}, state) {
        if (direction === "client") state.client_messages++;
        else state.upstream_messages++;
        // Return [newMessage] to replace, [] to drop, [a,b] to expand.
        // Keep setup/terminal/tool/usage control frames untouched when converting.
        // The actual upstream meter validates client output after conversion.
        return [message];
    },
    on_ws_close({phase}, state) {
        // Best-effort, bounded. Never rely on this for financial settlement,
        // durable delivery, or a hook that must run after process termination.
        state.final_phase = phase;
    }
};
