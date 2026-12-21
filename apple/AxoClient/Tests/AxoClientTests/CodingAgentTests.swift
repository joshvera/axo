import AxoProtocol
import Foundation
import XCTest

@testable import AxoClient

/// A new Session names its agent as axod does, and leaves Pi unsaid (RFD0072).
final class CodingAgentTests: XCTestCase {
  func testMixedSessionMetadataPreservesAgentIdentity() throws {
    let data = Data("""
      [
        {"hasAgent":true,"archived":false,"agent":"pi"},
        {"hasAgent":true,"archived":false,"agent":"agy"},
        {"hasAgent":true,"archived":false}
      ]
      """.utf8)
    let rows = try JSONDecoder().decode([SessionMetadata].self, from: data)
    XCTAssertEqual(rows.map(\.agent), [.pi, .agy, nil])
  }

  func testTheAgentIsNamedAsAxodNamesItAndPiIsLeftUnsaid() throws {
    let encoder = JSONEncoder()
    encoder.outputFormatting = .sortedKeys
    let pi = SessionCreateRequest(folder: nil, like: nil, name: nil)
    XCTAssertEqual(String(decoding: try encoder.encode(pi), as: UTF8.self), "{}")
    let claude = SessionCreateRequest(folder: nil, like: nil, name: nil, agent: .claudeCode)
    XCTAssertEqual(String(decoding: try encoder.encode(claude), as: UTF8.self), #"{"agent":"claude-code"}"#)
    let agy = SessionCreateRequest(folder: nil, like: nil, name: nil, agent: .agy)
    XCTAssertEqual(String(decoding: try encoder.encode(agy), as: UTF8.self), #"{"agent":"agy"}"#)
    XCTAssertEqual(CodingAgent.agy.displayName, "Antigravity")
    XCTAssertEqual(CodingAgent.allCases.map(\.rawValue), ["pi", "codex", "opencode", "claude-code", "agy"])
    XCTAssertEqual(try JSONDecoder().decode(CodingAgent.self, from: Data(#""opencode""#.utf8)), .opencode)
  }
}
