import XCTest
@testable import Koppa

/// Decodes the same fixtures the Rust and schema gates use.
final class ContractTests: XCTestCase {
    private func fixture(_ name: String) throws -> Data {
        let root = URL(filePath: #filePath).appending(path: "../../../../tests/fixtures").standardized
        return try Data(contentsOf: root.appending(path: name))
    }

    func testDecodesSharedFixtures() throws {
        let task = try JSONDecoder().decode(KoppaTask.self, from: fixture("valid/task.json"))
        XCTAssertEqual(task.phase, "succeeded")
        let event = try JSONDecoder().decode(TaskEvent.self, from: fixture("valid/event.json"))
        XCTAssertEqual(event.seq, 3)
    }

    func testRejectsMalformedAndUnsupportedPayloads() throws {
        XCTAssertThrowsError(try JSONDecoder().decode(TaskEvent.self, from: fixture("invalid/event-type.json")))
        let future = try JSONDecoder().decode(KoppaTask.self, from: fixture("invalid/task-version.json"))
        XCTAssertThrowsError(try APIClient.check(future.version))
    }

    func testParsesEventStreamLines() throws {
        let json = String(decoding: try fixture("valid/event.json"), as: UTF8.self).trimmingCharacters(in: .newlines)
        XCTAssertEqual(try APIClient.event("data: \(json)")?.seq, 3)
        XCTAssertNil(try APIClient.event("id: 3"))
        XCTAssertNil(try APIClient.event(""))
        XCTAssertThrowsError(try APIClient.event("data: {}"))
    }

    func testRefusesInvalidAuthorities() {
        XCTAssertNil(LocalTrust(pem: ""))
        XCTAssertNil(LocalTrust(pem: "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----"))
    }

    func testRequestsAreAuthenticated() throws {
        let client = APIClient(base: try XCTUnwrap(URL(string: "https://localhost:1")), token: "t")
        let request = client.request("v1/tasks")
        XCTAssertEqual(request.value(forHTTPHeaderField: "Authorization"), "Bearer t")
        XCTAssertEqual(request.url?.absoluteString, "https://localhost:1/v1/tasks")
    }
}
