import Foundation
import CRestaiClient

public enum RestaiClientError: Error { case closed, invalidEnvelope, engine(String) }
/// Use from URLSession data/byte callbacks; this object never opens a connection.
public final class RestaiClientSession {
    private let lock = NSLock()
    private var handle: UInt64
    public init(configJSON: Data) throws {
        let result = try configJSON.withUnsafeBytes { bytes in
            try Self.unpack(restai_client_new(bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count))
        }
        guard let value = result as? [String: Any], let number = value["handle"] as? NSNumber else { throw RestaiClientError.invalidEnvelope }
        handle = number.uint64Value
    }
    private static func unpack(_ buffer: RestaiClientBuffer) throws -> Any {
        defer { restai_client_buffer_free(buffer) }
        guard buffer.len <= 64 * 1024 * 1024, let pointer = buffer.data else { throw RestaiClientError.invalidEnvelope }
        let data = Data(bytes: pointer, count: buffer.len)
        guard let result = try JSONSerialization.jsonObject(with: data) as? [String: Any], let ok = result["ok"] as? Bool else { throw RestaiClientError.invalidEnvelope }
        if !ok { throw RestaiClientError.engine(result["error"] as? String ?? "unknown engine error") }
        return result["value"] ?? NSNull()
    }
    public func call(_ operation: UInt32, _ data: Data = Data()) throws -> Any {
        lock.lock(); defer { lock.unlock() }
        guard handle != 0 else { throw RestaiClientError.closed }
        return try data.withUnsafeBytes { bytes in
            try Self.unpack(restai_client_call(handle, operation, bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count))
        }
    }
    public func close() {
        lock.lock(); defer { lock.unlock() }
        if handle != 0 { _ = restai_client_close(handle); handle = 0 }
    }
    deinit { close() }
}
