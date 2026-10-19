#ifndef RESTAI_CLIENT_EMBED_H
#define RESTAI_CLIENT_EMBED_H
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef struct { uint8_t *data; size_t len; } RestaiClientBuffer;
enum { RESTAI_PREPARE=1, RESTAI_START_RESPONSE=2, RESTAI_PUSH=3,
       RESTAI_FINISH=4, RESTAI_CANCEL=5, RESTAI_BILLING=6, RESTAI_FAIL=7 };
/* All buffers contain UTF-8 JSON {ok,value} or {ok:false,error}.
   Read/copy before freeing exactly once; never free with the host allocator.
   Inputs remain caller-owned and must be readable for the entire call. */
uint32_t restai_client_abi_version(void);
RestaiClientBuffer restai_client_new(const uint8_t *config_json, size_t len);
RestaiClientBuffer restai_client_call(uint64_t handle, uint32_t operation, const uint8_t *data, size_t len);
uint32_t restai_client_close(uint64_t handle);
void restai_client_buffer_free(RestaiClientBuffer buffer);
#ifdef __cplusplus
}
#endif
#endif
