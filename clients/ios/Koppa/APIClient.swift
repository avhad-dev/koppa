import Foundation

enum APIError: Error, Equatable {
    case badResponse
    case status(Int)
    case unsupportedVersion(Int)
}

/// Typed client for the local authenticated API.
struct APIClient {
    let base: URL
    let token: String
    var session: URLSession = .shared

    func request(_ path: String, method: String = "GET") -> URLRequest {
        var request = URLRequest(url: base.appending(path: path))
        request.httpMethod = method
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        return request
    }

    func tasks() async throws -> [KoppaTask] {
        var tasks: [KoppaTask] = []
        while true {
            var next = request("v1/tasks")
            next.url?.append(queryItems: [URLQueryItem(name: "offset", value: String(tasks.count))])
            let page: [KoppaTask] = try await send(next)
            if page.isEmpty { return tasks }
            try page.forEach { try Self.check($0.version) }
            tasks += page
        }
    }

    func task(_ id: String) async throws -> KoppaTask {
        let task: KoppaTask = try await send(request("v1/tasks/\(id)"))
        try Self.check(task.version)
        return task
    }

    func act(_ action: String, on id: String) async throws -> KoppaTask {
        try await send(request("v1/tasks/\(id)/\(action)", method: "POST"))
    }

    /// Committed events after `cursor`, live until the task ends. Reconnect with
    /// the last `seq` received.
    func events(_ id: String, after cursor: Int) -> AsyncThrowingStream<TaskEvent, Error> {
        AsyncThrowingStream { continuation in
            let work = Task {
                do {
                    var request = request("v1/tasks/\(id)/events")
                    request.setValue(String(cursor), forHTTPHeaderField: "Last-Event-ID")
                    let (bytes, response) = try await session.bytes(for: request)
                    try Self.accept(response)
                    for try await line in bytes.lines {
                        if let event = try Self.event(line) { continuation.yield(event) }
                    }
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in work.cancel() }
        }
    }

    /// One line of a server-sent event stream; nil for ids, comments and blanks.
    static func event(_ line: String) throws -> TaskEvent? {
        guard line.hasPrefix("data: ") else { return nil }
        let event = try JSONDecoder().decode(TaskEvent.self, from: Data(line.dropFirst(6).utf8))
        try check(event.version)
        return event
    }

    static func check(_ version: Int) throws {
        guard version == 1 else { throw APIError.unsupportedVersion(version) }
    }

    private static func accept(_ response: URLResponse) throws {
        guard let http = response as? HTTPURLResponse else { throw APIError.badResponse }
        guard (200..<300).contains(http.statusCode) else { throw APIError.status(http.statusCode) }
    }

    private func send<T: Decodable>(_ request: URLRequest) async throws -> T {
        let (data, response) = try await session.data(for: request)
        try Self.accept(response)
        return try JSONDecoder().decode(T.self, from: data)
    }
}
