#include <jni.h>
#include "../../ffi/include/restai_client_embed.h"
#include <limits.h>
static jbyteArray copy_result(JNIEnv *env, RestaiClientBuffer result) {
    if (result.len > INT_MAX) { restai_client_buffer_free(result); return NULL; }
    jbyteArray array=(*env)->NewByteArray(env,(jsize)result.len);
    if(array) (*env)->SetByteArrayRegion(env,array,0,(jsize)result.len,(const jbyte*)result.data);
    restai_client_buffer_free(result); return array;
}
JNIEXPORT jbyteArray JNICALL Java_restai_clientembed_RestaiClientNative_create(JNIEnv *env,jclass klass,jbyteArray data) {
    (void)klass; if(!data)return NULL;
    jsize len=(*env)->GetArrayLength(env,data);jbyte *bytes=(*env)->GetByteArrayElements(env,data,NULL);
    if(!bytes)return NULL;
    RestaiClientBuffer result=restai_client_new((const uint8_t*)bytes,(size_t)len);
    (*env)->ReleaseByteArrayElements(env,data,bytes,JNI_ABORT);return copy_result(env,result);
}
JNIEXPORT jbyteArray JNICALL Java_restai_clientembed_RestaiClientNative_call(JNIEnv *env,jclass klass,jlong handle,jint operation,jbyteArray data) {
    (void)klass;jsize len=data?(*env)->GetArrayLength(env,data):0;
    jbyte *bytes=data?(*env)->GetByteArrayElements(env,data,NULL):NULL;
    if(data&&!bytes)return NULL;
    RestaiClientBuffer result=restai_client_call((uint64_t)handle,(uint32_t)operation,(const uint8_t*)bytes,(size_t)len);
    if(data)(*env)->ReleaseByteArrayElements(env,data,bytes,JNI_ABORT);return copy_result(env,result);
}
JNIEXPORT jboolean JNICALL Java_restai_clientembed_RestaiClientNative_close(JNIEnv *env,jclass klass,jlong handle) {
    (void)env;(void)klass;return restai_client_close((uint64_t)handle)?JNI_TRUE:JNI_FALSE;
}
