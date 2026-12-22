import Foundation

/// Wire types for `contracts/*.schema.json`, version 1. Keys use the wire
/// spelling so `scripts/check-ios` can compare them with the schemas.
struct KoppaTask: Decodable, Identifiable, Hashable {
    let version: Int
    let id: String
    let objective: String
    let acceptance: [String]
    let phase: String?
    let attempt: Int?
    let reason: String?
    let created_ms: Int?
}

struct TaskEvent: Decodable, Identifiable, Hashable {
    let version: Int
    let task_id: String
    let seq: Int
    let kind: String
    let phase: String?
    let attempt: Int?
    let effect: Int?
    let reason: String?
    var id: Int { seq }
}
