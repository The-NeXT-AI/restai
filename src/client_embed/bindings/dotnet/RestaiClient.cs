using System;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;

namespace Restai.ClientEmbed;
/// Transport-free wrapper; feed bytes from HttpClient on Windows/macOS/Linux.
public sealed class ClientSession : IDisposable {
    [StructLayout(LayoutKind.Sequential)]
    private struct Buffer { public IntPtr Data; public UIntPtr Length; }
    private const string Library = "restai_client_embed_ffi";
    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)] private static extern Buffer restai_client_new(byte[] data, UIntPtr length);
    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)] private static extern Buffer restai_client_call(ulong handle, uint operation, byte[] data, UIntPtr length);
    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)] private static extern uint restai_client_close(ulong handle);
    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)] private static extern void restai_client_buffer_free(Buffer buffer);
    private readonly object gate = new();
    private ulong handle;
    private static JsonElement Unpack(Buffer buffer) {
        try {
            ulong length = buffer.Length.ToUInt64();
            if (length > 64 * 1024 * 1024 || buffer.Data == IntPtr.Zero) throw new InvalidOperationException("Invalid ABI buffer");
            var bytes = new byte[(int)length]; Marshal.Copy(buffer.Data, bytes, 0, bytes.Length);
            using var document = JsonDocument.Parse(bytes); var root = document.RootElement;
            if (!root.GetProperty("ok").GetBoolean()) throw new InvalidOperationException(root.GetProperty("error").GetString());
            return root.GetProperty("value").Clone();
        } finally { restai_client_buffer_free(buffer); }
    }
    public ClientSession(string configJSON) {
        var bytes = Encoding.UTF8.GetBytes(configJSON);
        handle = Unpack(restai_client_new(bytes, (UIntPtr)bytes.Length)).GetProperty("handle").GetUInt64();
    }
    public JsonElement Call(uint operation, byte[]? input = null) {
        lock(gate) {
            if(handle == 0) throw new ObjectDisposedException(nameof(ClientSession));
            var bytes=input??Array.Empty<byte>();return Unpack(restai_client_call(handle, operation, bytes, (UIntPtr)bytes.Length));
        }
    }
    public void Dispose() { lock(gate) { if(handle != 0) {restai_client_close(handle);handle=0;} } GC.SuppressFinalize(this); }
    ~ClientSession() { Dispose(); }
}
