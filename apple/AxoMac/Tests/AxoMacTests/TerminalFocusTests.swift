import XCTest

@testable import AxoMac

@MainActor
final class TerminalFocusTests: XCTestCase {
  // axo (400) ← login shell (300) ← Ghostty (200) ← launchd (1)
  private let parents: [pid_t: pid_t] = [400: 300, 300: 200, 200: 1]

  func testTheWindowBelongsToTheNearestAncestorThatIsAnApplication() {
    let app = TerminalFocus.application(
      owning: 400, parent: { self.parents[$0] }, application: { $0 == 200 ? "Ghostty" : nil })
    XCTAssertEqual(app, "Ghostty")
  }

  func testNoApplicationBeforeLaunchdMeansNoWindowToFocus() {
    XCTAssertNil(
      TerminalFocus.application(
        owning: 400, parent: { self.parents[$0] }, application: { $0 == 1 ? "launchd" : nil }))
    XCTAssertNil(
      TerminalFocus.application(owning: 400, parent: { _ in nil }, application: { _ in nil as String? }))
  }

  func testALoopingOrEndlessAncestryStops() {
    XCTAssertNil(
      TerminalFocus.application(owning: 400, parent: { $0 }, application: { _ in nil as String? }))
    var asked = 0
    XCTAssertNil(
      TerminalFocus.application(
        owning: 9_000, parent: { asked += 1; return $0 + 1 }, application: { _ in nil as String? }))
    XCTAssertLessThanOrEqual(asked, TerminalFocus.maxAncestry)
  }

  func testThisProcessHasARealParent() {
    XCTAssertEqual(TerminalFocus.parent(of: getpid()), getppid())
  }

  func testParsesEnvironmentVariableFromProcArgs2Buffer() {
    var data = Data()
    var argc: Int32 = 2
    withUnsafeBytes(of: &argc) { data.append(contentsOf: $0) }
    data.append(contentsOf: "/usr/bin/axo\0\0\0".utf8)
    data.append(contentsOf: "axo\0attach\0".utf8)
    data.append(contentsOf: "FOO=bar\0REX_BLOCK=block:01a2-test\0TERM=xterm-ghostty\0\0".utf8)

    XCTAssertEqual(
      TerminalFocus.parseEnvironmentVariable("REX_BLOCK", fromProcArgs2: data),
      "block:01a2-test")
    XCTAssertEqual(
      TerminalFocus.parseEnvironmentVariable("FOO", fromProcArgs2: data),
      "bar")
    XCTAssertNil(TerminalFocus.parseEnvironmentVariable("MISSING", fromProcArgs2: data))
  }

  func testReadsEnvironmentVariableFromCurrentProcess() {
    XCTAssertEqual(
      TerminalFocus.environmentVariable("PATH", of: getpid()),
      ProcessInfo.processInfo.environment["PATH"])
  }

  func testRexLauncherBuildsSessionAndWindowArguments() {
    let folder = URL(fileURLWithPath: "/Users/vera/src/app")
    let cmd = ["/Applications/Axo.app/Contents/Helpers/axo", "attach", "abc"]

    XCTAssertEqual(
      TerminalLauncher.sessionNewArguments(folder: folder, windowLabel: "fix bug", command: cmd),
      [
        "new", "Axo",
        "-c", "/Users/vera/src/app",
        "--shell=none", "--json",
        "--window", "fix bug",
        "--", "/Applications/Axo.app/Contents/Helpers/axo", "attach", "abc",
      ])

    XCTAssertEqual(
      TerminalLauncher.windowNewArguments(
        sessionID: "session:123", folder: folder, windowLabel: "fix bug", command: cmd),
      [
        "window", "new",
        "-s", "session:123",
        "-c", "/Users/vera/src/app",
        "--shell=none", "--json",
        "fix bug",
        "--", "/Applications/Axo.app/Contents/Helpers/axo", "attach", "abc",
      ])

    XCTAssertEqual(
      TerminalLauncher.selectSessionArguments(
        clientID: "client:1",
        target: .init(sessionID: "session:123", windowID: "window:456")),
      ["-C", "client:1", "do", "session.select", "session_id=session:123", "window_id=window:456"])

    XCTAssertNil(TerminalLauncher.sanitizeLabel("  "))
    XCTAssertNil(TerminalLauncher.sanitizeLabel("--weird"))
    XCTAssertEqual(TerminalLauncher.sanitizeLabel("  my session "), "my session")
  }

  func testParsesAxoSessionIDFromEnvAndArguments() {
    // 1. Env var takes precedence
    var envBuf = Data()
    var argc: Int32 = 2
    withUnsafeBytes(of: &argc) { envBuf.append(contentsOf: $0) }
    envBuf.append(contentsOf: "/usr/bin/axo\0\0\0".utf8)
    envBuf.append(contentsOf: "axo\0attach\0".utf8)
    envBuf.append(contentsOf: "AXO_SESSION_ID=sid-from-env\0REX_BLOCK=block:1\0\0".utf8)
    XCTAssertEqual(TerminalFocus.parseAxoSessionID(fromProcArgs2: envBuf), "sid-from-env")

    // 2. Fallback to `axo attach <uuid>` argv
    var axoBuf = Data()
    var axoArgc: Int32 = 3
    withUnsafeBytes(of: &axoArgc) { axoBuf.append(contentsOf: $0) }
    axoBuf.append(contentsOf: "/Applications/Axo.app/Contents/Helpers/axo\0\0".utf8)
    axoBuf.append(
      contentsOf:
        "/Applications/Axo.app/Contents/Helpers/axo\0attach\05a42d9a4-92b0-4442-b397-881451703002\0"
        .utf8)
    axoBuf.append(contentsOf: "REX_BLOCK=block:2\0\0".utf8)
    XCTAssertEqual(
      TerminalFocus.parseAxoSessionID(fromProcArgs2: axoBuf),
      "5a42d9a4-92b0-4442-b397-881451703002")

    // 3. Fallback to `codex --remote unix://.../pi-sessions/<uuid>.codex.sock`
    XCTAssertEqual(
      TerminalFocus.parseAxoSessionID(fromArguments: [
        "/opt/bin/codex", "--remote",
        "unix:///Users/vera/.axo/server/pi-sessions/6e6d9aca-b35a-4fd6-ac02-ed04b974c264.codex.sock",
        "resume", "01a28bfd",
      ]),
      "6e6d9aca-b35a-4fd6-ac02-ed04b974c264")
  }

  func testRexLauncherResolvesPreferredSessionBeforeAxoFallback() {
    let sessionsJSON = Data(
      """
      {
        "sessions": [
          { "session_id": "session:ctrl", "label": "vrai-control" },
          { "session_id": "session:axo-1", "label": "Axo" }
        ]
      }
      """.utf8)

    // Exact session ID match
    XCTAssertEqual(
      TerminalLauncher.resolveTargetSession(
        in: sessionsJSON,
        preferred: .init(sessionID: "session:ctrl", label: "vrai-control"))?.sessionID,
      "session:ctrl")

    // Label match when session was recreated with a new ID
    XCTAssertEqual(
      TerminalLauncher.resolveTargetSession(
        in: sessionsJSON,
        preferred: .init(sessionID: "session:old-dead-id", label: "vrai-control"))?.sessionID,
      "session:ctrl")

    // Fallback to Axo when remembered session no longer exists
    XCTAssertEqual(
      TerminalLauncher.resolveTargetSession(
        in: sessionsJSON,
        preferred: .init(sessionID: "session:gone", label: "gone"))?.sessionID,
      "session:axo-1")

    // Environment flag passed through when provided
    let args = TerminalLauncher.windowNewArguments(
      sessionID: "session:ctrl",
      folder: URL(fileURLWithPath: "/tmp"),
      windowLabel: "vrai-coordinator",
      environment: ["AXO_SESSION_ID": "sid-1"],
      command: ["/bin/axo", "attach", "sid-1"])
    XCTAssertEqual(
      args,
      [
        "window", "new",
        "-s", "session:ctrl",
        "-c", "/tmp",
        "--shell=none", "--json",
        "--env", "AXO_SESSION_ID=sid-1",
        "vrai-coordinator",
        "--", "/bin/axo", "attach", "sid-1",
      ])
  }

  func testRexLauncherParsesSessionsAndMacAppClient() {
    let sessionsJSON = Data(
      """
      {
        "sessions": [
          { "session_id": "session:other", "label": "work" },
          { "session_id": "session:axo-1", "label": "Axo" }
        ]
      }
      """.utf8)
    XCTAssertEqual(TerminalLauncher.findAxoSessionID(in: sessionsJSON), "session:axo-1")

    let clientsJSON = Data(
      """
      {
        "clients": [
          {
            "client_id": "client:cli",
            "connection_state": "connected"
          },
          {
            "client_id": "client:mac-disconnected",
            "info": { "kind": "app", "platform": "macos", "name": "Rex" },
            "connection_state": "disconnected"
          },
          {
            "client_id": "client:mac-live",
            "info": { "kind": "app", "platform": "macos", "name": "Rex" },
            "connection_state": "connected"
          }
        ]
      }
      """.utf8)
    XCTAssertEqual(TerminalLauncher.macAppClientID(in: clientsJSON), "client:mac-live")
  }
}
