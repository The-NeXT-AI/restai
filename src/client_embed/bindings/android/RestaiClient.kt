package restai.clientembed
import org.json.JSONObject
import java.io.Closeable

/** Feed bytes from OkHttp/HttpURLConnection; no networking is done by this class.
 * Package both native libraries with the app and load them before construction. */
class RestaiClient(config: JSONObject) : Closeable {
    private var handle: Long = unpack(RestaiClientNative.create(config.toString().toByteArray(Charsets.UTF_8))).getLong("handle")
    @Synchronized fun call(operation: Int, input: ByteArray = byteArrayOf()): JSONObject {
        check(handle != 0L) { "Session closed" }
        return unpack(RestaiClientNative.call(handle, operation, input))
    }
    fun prepare(body: ByteArray) = call(1, body)
    fun start(status: Int, contentType: String) = call(2, JSONObject().put("status",status).put("content_type",contentType).toString().toByteArray(Charsets.UTF_8))
    fun push(bytes: ByteArray) = call(3,bytes)
    fun finish() = call(4)
    fun cancel() = call(5)
    fun billing() = call(6)
    @Synchronized override fun close() {
        if(handle != 0L) { RestaiClientNative.close(handle); handle = 0L }
    }
    companion object {
        private fun unpack(bytes: ByteArray?): JSONObject {
            val value = JSONObject(String(requireNotNull(bytes) { "JNI allocation failed" }, Charsets.UTF_8))
            check(value.getBoolean("ok")) { value.optString("error", "Unknown client engine error") }
            return value.getJSONObject("value")
        }
        fun output(packet: JSONObject): ByteArray {
            val data = packet.getJSONArray("data")
            return ByteArray(data.length()) { data.getInt(it).toByte() }
        }
    }
}
