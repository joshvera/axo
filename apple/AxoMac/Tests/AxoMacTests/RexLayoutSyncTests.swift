import AxoProtocol
import XCTest

@testable import AxoMac

@MainActor
final class RexLayoutSyncTests: XCTestCase {
  private func isolatedDefaults() -> UserDefaults {
    let suite = "RexLayoutSyncTests.\(UUID().uuidString)"
    let defaults = UserDefaults(suiteName: suite)!
    defaults.removePersistentDomain(forName: suite)
    return defaults
  }

  func testParsesRexServerEvents() {
    let renamed = Data(
      """
      {"type":"session_event","payload":{"session_id":"session:1","event":{"type":"window_label_changed","payload":{"window_id":"window:1","label":"vrai-coordinator"}}}}
      """.utf8)
    XCTAssertEqual(
      RexServerEvent.parse(line: renamed),
      .windowLabelChanged(sessionID: "session:1", windowID: "window:1", label: "vrai-coordinator"))

    let created = Data(
      """
      {"type":"session_created","payload":{"session":{"session_id":"session:2","label":"vrai-control"}}}
      """.utf8)
    XCTAssertEqual(
      RexServerEvent.parse(line: created),
      .sessionCreated(sessionID: "session:2", label: "vrai-control"))

    let winCreated = Data(
      """
      {"type":"session_event","payload":{"session_id":"session:2","event":{"type":"window_created","payload":{"window_id":"window:1","label":"vrai-coordinator"}}}}
      """.utf8)
    XCTAssertEqual(
      RexServerEvent.parse(line: winCreated),
      .windowCreated(sessionID: "session:2", windowID: "window:1", label: "vrai-coordinator"))

    let winClosed = Data(
      """
      {"type":"session_event","payload":{"session_id":"session:1","event":{"type":"window_closed","payload":{"window_id":"window:1"}}}}
      """.utf8)
    XCTAssertEqual(
      RexServerEvent.parse(line: winClosed),
      .windowClosed(sessionID: "session:1", windowID: "window:1"))
  }

  func testTransferUpdatesRememberedRexSessionAndClosePreservesIt() {
    let defaults = isolatedDefaults()
    let store = RexPlacementStore(defaults: defaults)
    let sync = RexLayoutSync(
      placementStore: store,
      currentAxoDisplayName: { _ in "vrai-coordinator" },
      renameAxoSession: { _, _ in },
      renameRexWindow: { _, _, _ in true })

    sync.apply(.sessionCreated(sessionID: "session:axo", label: "Axo"))
    sync.apply(.sessionCreated(sessionID: "session:ctrl", label: "vrai-control"))
    sync.recordAttachment(
      axoSessionID: "axo-1",
      rexSessionID: "session:axo",
      rexSessionLabel: "Axo",
      windowID: "window:1",
      blockID: "block:1")

    XCTAssertEqual(
      sync.preferredRexSession(for: "axo-1"),
      .init(sessionID: "session:axo", label: "Axo"))

    // Simulate `session.transfer_window` from Axo -> vrai-control.
    sync.apply(.windowClosed(sessionID: "session:axo", windowID: "window:1"))
    sync.apply(.blockClosed(sessionID: "session:axo", blockID: "block:1"))
    sync.apply(.blockCreated(sessionID: "session:ctrl", blockID: "block:1"))
    sync.apply(
      .windowCreated(sessionID: "session:ctrl", windowID: "window:1", label: "vrai-coordinator"))

    XCTAssertEqual(
      sync.preferredRexSession(for: "axo-1"),
      .init(sessionID: "session:ctrl", label: "vrai-control"))

    // Closing the Rex tab preserves the remembered Rex session for the next reopen.
    sync.apply(.windowClosed(sessionID: "session:ctrl", windowID: "window:1"))
    XCTAssertEqual(
      sync.preferredRexSession(for: "axo-1"),
      .init(sessionID: "session:ctrl", label: "vrai-control"))

    // Persisted across restarts.
    let reloaded = RexPlacementStore(defaults: defaults)
    XCTAssertEqual(
      reloaded.placement(for: "axo-1"),
      .init(sessionID: "session:ctrl", label: "vrai-control"))
  }

  func testBidirectionalRenameSyncDoesNotLoopAndIgnoresDefaultLabels() async {
    let defaults = isolatedDefaults()
    let store = RexPlacementStore(defaults: defaults)

    var axoRenames: [(SessionID, String)] = []
    var rexRenames: [(String, String, String)] = []
    var currentName = "vrai-coordinator"
    let axoRenamedExp = expectation(description: "axo renamed from rex")
    let rexRenamedExp = expectation(description: "rex renamed from axo")

    let sync = RexLayoutSync(
      placementStore: store,
      currentAxoDisplayName: { _ in currentName },
      renameAxoSession: { sid, name in
        axoRenames.append((sid, name))
        currentName = name
        axoRenamedExp.fulfill()
      },
      renameRexWindow: { sid, wid, label in
        await MainActor.run {
          rexRenames.append((sid, wid, label))
          rexRenamedExp.fulfill()
        }
        return true
      })

    let axoSID = SessionID(rawValue: "5a42d9a4-92b0-4442-b397-881451703002")!
    let axoID = axoSID.rawValue

    sync.recordAttachment(
      axoSessionID: axoID,
      rexSessionID: "session:ctrl",
      rexSessionLabel: "vrai-control",
      windowID: "window:1",
      blockID: "block:1")

    // Initial catalog snapshot seeds known name without renaming Rex.
    sync.syncSessionNames([
      TerminalSession(
        id: axoSID, folder: "/tmp", shells: [], name: "Session 2", manualName: "vrai-coordinator")
    ])
    XCTAssertTrue(rexRenames.isEmpty)

    // Default Rex window label is ignored.
    sync.apply(.windowLabelChanged(sessionID: "session:ctrl", windowID: "window:1", label: "Window 4a5a7122"))
    XCTAssertTrue(axoRenames.isEmpty)

    // 1. User renames tab in Rex -> renames Axo session.
    sync.apply(.windowLabelChanged(sessionID: "session:ctrl", windowID: "window:1", label: "coord-v2"))
    await fulfillment(of: [axoRenamedExp], timeout: 1.0)
    XCTAssertEqual(axoRenames.count, 1)
    XCTAssertEqual(axoRenames.first?.0, axoSID)
    XCTAssertEqual(axoRenames.first?.1, "coord-v2")

    // Echo back from Axo catalog snapshot must NOT loop back to Rex.
    sync.syncSessionNames([
      TerminalSession(
        id: axoSID, folder: "/tmp", shells: [], name: "Session 2", manualName: "coord-v2")
    ])
    XCTAssertTrue(rexRenames.isEmpty)

    // 2. User renames session in Axo -> renames Rex window.
    sync.syncSessionNames([
      TerminalSession(
        id: axoSID, folder: "/tmp", shells: [], name: "Session 2", manualName: "coord-v3")
    ])
    await fulfillment(of: [rexRenamedExp], timeout: 1.0)
    XCTAssertEqual(rexRenames.count, 1)
    XCTAssertEqual(rexRenames.first?.0, "session:ctrl")
    XCTAssertEqual(rexRenames.first?.1, "window:1")
    XCTAssertEqual(rexRenames.first?.2, "coord-v3")

    // Echo back from Rex event must NOT loop back to Axo.
    sync.apply(.windowLabelChanged(sessionID: "session:ctrl", windowID: "window:1", label: "coord-v3"))
    try? await Task.sleep(for: .milliseconds(20))
    XCTAssertEqual(axoRenames.count, 1)
  }
}
