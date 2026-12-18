import Foundation
// Same encoding and same URL building as HostClient.file (client/Sources/SwitchboardTransport/HostClient.swift).
let port = CommandLine.arguments[1]
let base = URL(string: "http://127.0.0.1:\(port)/api/v1/")!
let names = ["my notes.md", "caf\u{e9}.md", "a?b#c.md", "50%.md", "lit%2Eb.md", "a+b;c&d.md", "dir/x y.md", "back\\slash.md", "%2e%2e/x"]
for name in names {
    let escaped = name.split(separator: "/", omittingEmptySubsequences: false)
        .map { $0.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? String($0) }
        .joined(separator: "/")
    let url = base.appendingPathComponent("projects/P/files/\(escaped)")
    print("NAME \(name.debugDescription) ESCAPED \(escaped) URL \(url.absoluteString)")
    var req = URLRequest(url: url); req.httpMethod = "GET"; req.timeoutInterval = 2
    let sem = DispatchSemaphore(value: 0)
    URLSession.shared.dataTask(with: req) { _, _, _ in sem.signal() }.resume()
    sem.wait()
}
