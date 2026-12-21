// Tiny CLI for the desktop benchmark: finds on-screen windows that belong to an app bundle.
//
//   winpoll count <bundle-path>             one look; JSON with the window count and pids
//   winpoll wait  <bundle-path> <seconds>   prints "ready", then polls every 5 ms and prints
//                                           JSON with the epoch time of the first window
//
// A window counts when it is on screen, on layer 0 (a normal window, not a menu or a
// tooltip), visible (alpha > 0) and at least 200x150 points. It belongs to the app when the
// executable of its owner process lies inside <bundle-path>. No screen-recording permission
// is needed: only owner, size and layer are read, never window titles or contents.
import Darwin
import Foundation
import CoreGraphics

setvbuf(stdout, nil, _IOLBF, 0)

func executablePath(_ pid: pid_t, _ cache: inout [pid_t: String]) -> String {
    if let hit = cache[pid] { return hit }
    var buffer = [CChar](repeating: 0, count: 4096)
    let length = proc_pidpath(pid, &buffer, UInt32(buffer.count))
    let path = length > 0 ? String(cString: buffer) : ""
    cache[pid] = path
    return path
}

func windows(in prefix: String, _ cache: inout [pid_t: String]) -> [[String: Any]] {
    let options: CGWindowListOption = [.optionOnScreenOnly, .excludeDesktopElements]
    guard let list = CGWindowListCopyWindowInfo(options, kCGNullWindowID) as? [[String: Any]] else {
        return []
    }
    var found: [[String: Any]] = []
    for window in list {
        guard (window[kCGWindowLayer as String] as? Int) == 0,
              let pid = window[kCGWindowOwnerPID as String] as? Int,
              (window[kCGWindowAlpha as String] as? Double ?? 1) > 0,
              let bounds = window[kCGWindowBounds as String] as? [String: Double],
              let width = bounds["Width"], let height = bounds["Height"],
              width >= 200, height >= 150 else { continue }
        if executablePath(pid_t(pid), &cache).hasPrefix(prefix + "/") {
            found.append(["pid": pid, "width": width, "height": height])
        }
    }
    return found
}

func emit(_ object: [String: Any]) {
    let data = try! JSONSerialization.data(withJSONObject: object, options: [.sortedKeys])
    print(String(data: data, encoding: .utf8)!)
}

let args = CommandLine.arguments
guard args.count >= 3 else {
    FileHandle.standardError.write("usage: winpoll count|wait <bundle-path> [seconds]\n".data(using: .utf8)!)
    exit(2)
}
var cache: [pid_t: String] = [:]
let prefix = args[2].hasSuffix("/") ? String(args[2].dropLast()) : args[2]

switch args[1] {
case "count":
    let found = windows(in: prefix, &cache)
    emit(["windows": found.count, "pids": Array(Set(found.compactMap { $0["pid"] as? Int })).sorted()])
case "wait":
    let timeout = args.count > 3 ? Double(args[3]) ?? 60 : 60
    print("ready")
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        let found = windows(in: prefix, &cache)
        if let first = found.first {
            emit(["found": true, "time": Date().timeIntervalSince1970, "pid": first["pid"]!,
                  "width": first["width"]!, "height": first["height"]!])
            exit(0)
        }
        usleep(5000)
        cache = cache.filter { $0.value != "" }  // retry pids whose path was not readable yet
    }
    emit(["found": false, "time": Date().timeIntervalSince1970])
    exit(1)
default:
    exit(2)
}
