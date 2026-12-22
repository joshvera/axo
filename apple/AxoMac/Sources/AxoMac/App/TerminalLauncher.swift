import AppKit
import Foundation

/// Opens the person's terminal application (Rex) running the bundled `axo` CLI. Axo no longer draws
/// terminals: Rex (or whatever runs `axo`) renders, and axod keeps owning the Session.
///
/// All Axo-launched terminals live as windows (tabs) inside a single Rex session named `Axo`,
/// created on demand if it does not already exist.
enum TerminalLauncher {
  struct LaunchError: LocalizedError, Equatable {
    let message: String
    var errorDescription: String? { message }
  }

  static let rexBundleID = "com.superlogical.rex"
  static let axoSessionLabel = "Axo"

  struct ProcessResult: Sendable, Equatable {
    let exitCode: Int32
    let stdout: Data
    let stderr: Data
  }

  /// Remembered Rex session where a given Axo Session last lived.
  struct RexSessionPreference: Codable, Equatable, Sendable {
    let sessionID: String
    let label: String?
  }

  /// Live location of a Rex block on the local Rex server.
  struct RexBlockLocation: Equatable, Sendable {
    let sessionID: String
    let windowID: String?
    let blockID: String
  }

  /// Result of launching a new Rex window/session.
  struct RexLaunchOutcome: Equatable, Sendable {
    let sessionID: String
    let sessionLabel: String?
    let windowID: String?
    let blockID: String?
  }

  /// Runs `arguments` (first element `axo`, replaced by the bundled CLI) in a new window of the
  /// remembered Rex session (or the default `Axo` Rex session) working in `folder`, then selects
  /// it in Rex. Returns the reason it could not, worded for the person.
  static func run(
    _ arguments: [String],
    in folder: URL,
    windowLabel: String? = nil,
    sessionID: String? = nil,
    preferredSession: RexSessionPreference? = nil,
    onLaunched: (@MainActor (RexLaunchOutcome) -> Void)? = nil
  ) async -> Error? {
    guard let rexApp = await MainActor.run(body: {
      NSWorkspace.shared.urlForApplication(withBundleIdentifier: rexBundleID)
    }) else {
      return LaunchError(
        message: "Install Rex to open Sessions from Axo, or run “axo” in any terminal.")
    }
    guard let rexCLI = rexCLI(in: rexApp) else {
      return LaunchError(message: "This Rex app has no bundled “rex” command.")
    }
    guard let axo = bundledCLI() else {
      return LaunchError(message: "This Axo has no bundled “axo” command.")
    }

    let command = [axo.path] + arguments.dropFirst()
    let cleanWindowLabel = sanitizeLabel(windowLabel)
    let env: [String: String] = sessionID.map { ["AXO_SESSION_ID": $0] } ?? [:]

    do {
      let resolvedSession = try await resolveTargetSession(
        rexCLI: rexCLI, preferred: preferredSession)
      let target: RexTarget
      let outcome: RexLaunchOutcome
      if let resolved = resolvedSession {
        let rexArgs = windowNewArguments(
          sessionID: resolved.sessionID,
          folder: folder,
          windowLabel: cleanWindowLabel,
          environment: env,
          command: command)
        let result = try await runProcess(rexCLI, arguments: rexArgs)
        guard result.exitCode == 0 else {
          return LaunchError(message: errorMessage("Rex could not open a new tab", from: result))
        }
        let created = try? JSONDecoder().decode(WindowNewResponse.self, from: result.stdout)
        target = RexTarget(sessionID: resolved.sessionID, windowID: created?.windowID)
        outcome = RexLaunchOutcome(
          sessionID: resolved.sessionID,
          sessionLabel: resolved.label,
          windowID: created?.windowID,
          blockID: created?.blockIDs?.first)
      } else {
        let rexArgs = sessionNewArguments(
          folder: folder,
          windowLabel: cleanWindowLabel,
          environment: env,
          command: command)
        let result = try await runProcess(rexCLI, arguments: rexArgs)
        guard result.exitCode == 0 else {
          return LaunchError(
            message: errorMessage("Rex could not create the Axo session", from: result))
        }
        let created = try JSONDecoder().decode(SessionNewResponse.self, from: result.stdout)
        let initialWindow = created.initialWindows?.first
        target = RexTarget(
          sessionID: created.sessionID, windowID: initialWindow?.windowID)
        outcome = RexLaunchOutcome(
          sessionID: created.sessionID,
          sessionLabel: axoSessionLabel,
          windowID: initialWindow?.windowID,
          blockID: initialWindow?.blockIDs?.first)
      }

      if let onLaunched {
        await onLaunched(outcome)
      }
      await showInRex(target, rexApp: rexApp, rexCLI: rexCLI)
      return nil
    } catch {
      return error
    }
  }

  /// Focuses a specific Rex block (`REX_BLOCK`) inside its session and brings Rex to the front.
  /// Returns true when the block exists on the local Rex server and was focused.
  static func focusRexBlock(_ blockID: String) async -> Bool {
    await focusRexBlockLocation(blockID) != nil
  }

  /// Focuses a specific Rex block (`REX_BLOCK`) and returns its live `(sessionID, windowID, blockID)`.
  static func focusRexBlockLocation(_ blockID: String) async -> RexBlockLocation? {
    guard let rexApp = await MainActor.run(body: {
      NSWorkspace.shared.urlForApplication(withBundleIdentifier: rexBundleID)
    }),
      let rexCLI = rexCLI(in: rexApp)
    else { return nil }

    guard let location = await inspectRexBlock(blockID, rexCLI: rexCLI) else { return nil }

    _ = try? await runProcess(
      rexCLI, arguments: ["focus", "-s", location.sessionID, blockID])
    await showInRex(
      RexTarget(sessionID: location.sessionID, windowID: location.windowID),
      rexApp: rexApp,
      rexCLI: rexCLI)
    return location
  }

  /// Inspects a Rex block on the local Rex server without changing focus.
  static func inspectRexBlock(_ blockID: String) async -> RexBlockLocation? {
    guard let rexCLI = await installedRexCLI() else { return nil }
    return await inspectRexBlock(blockID, rexCLI: rexCLI)
  }

  /// Lists all sessions currently on the local Rex server.
  static func listRexSessions() async -> [SessionListResponse.Session] {
    guard let rexCLI = await installedRexCLI(),
      let result = try? await runProcess(rexCLI, arguments: ["session", "ls", "--json"]),
      result.exitCode == 0,
      let list = try? JSONDecoder().decode(SessionListResponse.self, from: result.stdout)
    else { return [] }
    return list.sessions
  }

  /// Renames a Rex window (`rex window rename -s <sessionID> <windowID> <label>`).
  @discardableResult
  static func renameRexWindow(sessionID: String, windowID: String, label: String) async -> Bool {
    guard let clean = sanitizeLabel(label),
      let rexCLI = await installedRexCLI(),
      let result = try? await runProcess(
        rexCLI, arguments: ["window", "rename", "-s", sessionID, windowID, clean])
    else { return false }
    return result.exitCode == 0
  }

  /// Brings `Rex.app` to the front (launching it if not already running).
  static func activateInstalledRex() async {
    guard let rexApp = await MainActor.run(body: {
      NSWorkspace.shared.urlForApplication(withBundleIdentifier: rexBundleID)
    }) else { return }
    _ = await activateRexApp(rexApp)
  }

  /// Returns the path to the bundled `rex` CLI inside `Rex.app`, if installed.
  static func installedRexCLI() async -> URL? {
    guard let rexApp = await MainActor.run(body: {
      NSWorkspace.shared.urlForApplication(withBundleIdentifier: rexBundleID)
    }) else { return nil }
    return rexCLI(in: rexApp)
  }

  private static func inspectRexBlock(_ blockID: String, rexCLI: URL) async -> RexBlockLocation? {
    guard
      let inspectResult = try? await runProcess(
        rexCLI, arguments: ["block", "inspect", "-s", blockID, blockID, "--json"]),
      inspectResult.exitCode == 0,
      let inspected = try? JSONDecoder().decode(
        BlockInspectResponse.self, from: inspectResult.stdout)
    else { return nil }
    return RexBlockLocation(
      sessionID: inspected.sessionID, windowID: inspected.block.windowID, blockID: blockID)
  }

  static func bundledCLI() -> URL? {
    let url = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/axo")
    return FileManager.default.isExecutableFile(atPath: url.path) ? url : nil
  }

  static func rexCLI(in rexApp: URL) -> URL? {
    let url = rexApp.appendingPathComponent(
      "Contents/Helpers/Rex Server.rex/Contents/MacOS/rex")
    return FileManager.default.isExecutableFile(atPath: url.path) ? url : nil
  }

  // MARK: - Argument & JSON helpers (internal for tests)

  struct RexTarget: Equatable, Sendable {
    let sessionID: String
    let windowID: String?
  }

  struct SessionListResponse: Decodable {
    struct Session: Decodable {
      let sessionID: String
      let label: String?
      enum CodingKeys: String, CodingKey {
        case sessionID = "session_id"
        case label
      }
    }
    let sessions: [Session]
  }

  struct SessionNewResponse: Decodable {
    struct InitialWindow: Decodable {
      let windowID: String?
      let blockIDs: [String]?
      enum CodingKeys: String, CodingKey {
        case windowID = "window_id"
        case blockIDs = "block_ids"
      }
    }
    let sessionID: String
    let initialWindows: [InitialWindow]?
    enum CodingKeys: String, CodingKey {
      case sessionID = "session_id"
      case initialWindows = "initial_windows"
    }
  }

  struct WindowNewResponse: Decodable {
    let windowID: String?
    let blockIDs: [String]?
    enum CodingKeys: String, CodingKey {
      case windowID = "window_id"
      case blockIDs = "block_ids"
    }
  }

  struct BlockInspectResponse: Decodable {
    struct Block: Decodable {
      let windowID: String?
      enum CodingKeys: String, CodingKey {
        case windowID = "window_id"
      }
    }
    let sessionID: String
    let block: Block
    enum CodingKeys: String, CodingKey {
      case sessionID = "session_id"
      case block
    }
  }

  struct ClientListResponse: Decodable {
    struct Client: Decodable {
      struct Info: Decodable {
        let kind: String?
        let platform: String?
        let name: String?
      }
      let clientID: String
      let info: Info?
      let connectionState: String?
      enum CodingKeys: String, CodingKey {
        case clientID = "client_id"
        case info
        case connectionState = "connection_state"
      }
    }
    let clients: [Client]
  }

  static func sanitizeLabel(_ raw: String?) -> String? {
    guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines),
      !trimmed.isEmpty,
      !trimmed.hasPrefix("-")
    else { return nil }
    return trimmed
  }

  static func windowNewArguments(
    sessionID: String,
    folder: URL,
    windowLabel: String?,
    environment: [String: String] = [:],
    command: [String]
  ) -> [String] {
    var args = [
      "window", "new",
      "-s", sessionID,
      "-c", folder.path,
      "--shell=none",
      "--json",
    ]
    for key in environment.keys.sorted() {
      if let value = environment[key] {
        args.append(contentsOf: ["--env", "\(key)=\(value)"])
      }
    }
    if let windowLabel {
      args.append(windowLabel)
    }
    args.append("--")
    args.append(contentsOf: command)
    return args
  }

  static func sessionNewArguments(
    folder: URL,
    windowLabel: String?,
    environment: [String: String] = [:],
    command: [String]
  ) -> [String] {
    var args = [
      "new", axoSessionLabel,
      "-c", folder.path,
      "--shell=none",
      "--json",
    ]
    for key in environment.keys.sorted() {
      if let value = environment[key] {
        args.append(contentsOf: ["--env", "\(key)=\(value)"])
      }
    }
    if let windowLabel {
      args.append(contentsOf: ["--window", windowLabel])
    }
    args.append("--")
    args.append(contentsOf: command)
    return args
  }

  static func selectSessionArguments(clientID: String, target: RexTarget) -> [String] {
    var args = ["-C", clientID, "do", "session.select", "session_id=\(target.sessionID)"]
    if let windowID = target.windowID {
      args.append("window_id=\(windowID)")
    }
    return args
  }

  static func findAxoSessionID(in data: Data) -> String? {
    resolveTargetSession(in: data, preferred: nil)?.sessionID
  }

  /// Resolves which Rex session a newly launched Axo tab should open in:
  /// 1. Exact match on `preferred.sessionID`,
  /// 2. Label match on `preferred.label` (in case the Rex session was recreated with the same name),
  /// 3. Fallback to the default `"Axo"` session.
  static func resolveTargetSession(
    in data: Data,
    preferred: RexSessionPreference?
  ) -> SessionListResponse.Session? {
    guard let list = try? JSONDecoder().decode(SessionListResponse.self, from: data) else {
      return nil
    }
    if let preferred {
      if let exact = list.sessions.first(where: { $0.sessionID == preferred.sessionID }) {
        return exact
      }
      if let label = preferred.label, !label.isEmpty,
        let byLabel = list.sessions.first(where: { $0.label == label })
      {
        return byLabel
      }
    }
    return list.sessions.first { $0.label == axoSessionLabel }
  }

  static func macAppClientID(in data: Data) -> String? {
    guard let list = try? JSONDecoder().decode(ClientListResponse.self, from: data) else {
      return nil
    }
    let connectedApps = list.clients.filter {
      $0.connectionState == "connected" && $0.info?.kind == "app" && $0.info?.platform == "macos"
    }
    return (connectedApps.first { $0.info?.name == "Rex" } ?? connectedApps.first)?.clientID
  }

  // MARK: - Rex process & app control

  private static func resolveTargetSession(
    rexCLI: URL,
    preferred: RexSessionPreference?
  ) async throws -> SessionListResponse.Session? {
    let result = try await runProcess(rexCLI, arguments: ["session", "ls", "--json"])
    guard result.exitCode == 0 else { return nil }
    return resolveTargetSession(in: result.stdout, preferred: preferred)
  }

  private static func showInRex(_ target: RexTarget, rexApp: URL, rexCLI: URL) async {
    let wasRunning = await activateRexApp(rexApp)
    let attempts = wasRunning ? 1 : 10
    for attempt in 0..<attempts {
      if let clientID = await connectedMacClientID(rexCLI: rexCLI) {
        _ = try? await runProcess(
          rexCLI, arguments: selectSessionArguments(clientID: clientID, target: target))
        return
      }
      if attempt + 1 < attempts {
        try? await Task.sleep(for: .milliseconds(200))
      }
    }
  }

  private static func connectedMacClientID(rexCLI: URL) async -> String? {
    guard let result = try? await runProcess(rexCLI, arguments: ["client", "ls", "--json"]),
      result.exitCode == 0
    else { return nil }
    return macAppClientID(in: result.stdout)
  }

  @MainActor
  private static func activateRexApp(_ rexApp: URL) async -> Bool {
    if let running = NSRunningApplication.runningApplications(withBundleIdentifier: rexBundleID)
      .first(where: { !$0.isTerminated })
    {
      running.unhide()
      running.activate(from: .current, options: [.activateAllWindows])
      return true
    }
    let config = NSWorkspace.OpenConfiguration()
    config.activates = true
    _ = try? await NSWorkspace.shared.openApplication(at: rexApp, configuration: config)
    return false
  }

  private static func errorMessage(_ prefix: String, from result: ProcessResult) -> String {
    let detail = String(data: result.stderr, encoding: .utf8)?
      .trimmingCharacters(in: .whitespacesAndNewlines)
    if let detail, !detail.isEmpty {
      return "\(prefix): \(detail)"
    }
    return "\(prefix) (exit \(result.exitCode))."
  }

  private static func runProcess(_ executable: URL, arguments: [String]) async throws
    -> ProcessResult
  {
    try await Task.detached(priority: .userInitiated) {
      let process = Process()
      process.executableURL = executable
      process.arguments = arguments
      let stdoutPipe = Pipe()
      let stderrPipe = Pipe()
      process.standardOutput = stdoutPipe
      process.standardError = stderrPipe
      try process.run()
      let stdout = stdoutPipe.fileHandleForReading.readDataToEndOfFile()
      let stderr = stderrPipe.fileHandleForReading.readDataToEndOfFile()
      process.waitUntilExit()
      return ProcessResult(exitCode: process.terminationStatus, stdout: stdout, stderr: stderr)
    }.value
  }
}
