package restai.clientembed;
/** Load the ABI library and then the JNI shim from the host app. The shim
 * accepts UTF-8 bytes, NOT JNI modified-UTF8 strings (supplementary Unicode). */
public final class RestaiClientNative {
    private RestaiClientNative() {}
    public static native byte[] create(byte[] config);
    public static native byte[] call(long handle, int operation, byte[] input);
    public static native boolean close(long handle);
}
