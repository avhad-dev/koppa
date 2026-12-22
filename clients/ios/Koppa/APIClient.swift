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
        let tasks: [KoppaTask] = try await send(request("v1/tasks"))
        try tasks.forEach { try Self.check($0.version) }
        return tasks
    }

    func task(_ id: String) async throws -> KoppaTask {
        let task: KoppaTask = try await send(request("v1/tasks/\(id)"))
        try Self.check(task.version)
        return task
    }

    static func check(_ version: Int) throws {
        guard version == 1 else { throw APIError.unsupportedVersion(version) }
    }

    private func send<T: Decodable>(_ request: URLRequest) async throws -> T {
        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else { throw APIError.badResponse }
        guard (200..<300).contains(http.statusCode) else { throw APIError.status(http.statusCode) }
        return try JSONDecoder().decode(T.self, from: data)
    }
}
