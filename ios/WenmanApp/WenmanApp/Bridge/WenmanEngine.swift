import Foundation

enum WenmanEngine {
    private static func takeOwnedString(_ pointer: UnsafeMutablePointer<CChar>?) -> String {
        guard let pointer else {
            return "FFI 返回了空指针"
        }
        defer { wenman_engine_string_free(pointer) }
        return String(cString: pointer)
    }

    static var version: String {
        takeOwnedString(wenman_engine_version())
    }

    static func greet(_ name: String) -> String {
        name.withCString { cName in
            takeOwnedString(wenman_engine_greet(cName))
        }
    }
}
