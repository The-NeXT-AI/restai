// The stateless Codex Responses request asks for provider-encrypted state.
// Chat Completions cannot return it, but can replay visible reasoning summaries.
export const hooks = {
    on_request(request) {
        if (request.store === false &&
            Array.isArray(request.include) &&
            request.include.length === 1 &&
            request.include[0] === 'reasoning.encrypted_content') {
            delete request.include;
            delete request.client_metadata;
            delete request.prompt_cache_key;
        }

        if (Array.isArray(request.input)) {
            for (const item of request.input) {
                if (item?.type !== 'reasoning' || !Array.isArray(item.summary) || item.summary.length === 0) {
                    continue;
                }
                if (item.content === null) {
                    delete item.content;
                }
                if (item.encrypted_content === null) {
                    delete item.encrypted_content;
                }
            }
        }
        return request;
    },
};
