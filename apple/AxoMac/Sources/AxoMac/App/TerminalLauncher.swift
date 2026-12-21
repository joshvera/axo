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

  /// Runs `arguments` (first element `axo`, replaced by the bundled CLI) in a new window of the
  /// `Axo` Rex session working in `folder`, then selects it in Rex. Returns the reason it could
  /// not, worded for the person.
  static func run(
    _ arguments: [String],
    in folder: URL,
    windowLabel: String? = nil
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

    do {
      let existingSessionID = try await findAxoSessionID(rexCLI: rexCLI)
      let target: RexTarget
      if let sessionID = existingSessionID {
        let rexArgs = windowNewArguments(
          sessionID: sessionID, folder: folder, windowLabel: cleanWindowLabel, command: command)
        let result = try await runProcess(rexCLI, arguments: rexArgs)
        guard result.exitCode == 0 else {
          return LaunchError(message: errorMessage("Rex could not open a new tab", from: result))
        }
        let created = try? JSONDecoder().decode(WindowNewResponse.self, from: result.stdout)
        target = RexTarget(sessionID: sessionID, windowID: created?.windowID)
      } else {
        let rexArgs = sessionNewArguments(
          folder: folder, windowLabel: cleanWindowLabel, command: command)
        let result = try await runProcess(rexCLI, arguments: rexArgs)
        guard result.exitCode == 0 else {
          return LaunchError(
            message: errorMessage("Rex could not create the Axo session", from: result))
        }
        let created = try JSONDecoder().decode(SessionNewResponse.self, from: result.stdout)
        target = RexTarget(
          sessionID: created.sessionID, windowID: created.initialWindows?.first?.windowID)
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
    guard let rexApp = await MainActor.run(body: {
      NSWorkspace.shared.urlForApplication(withBundleIdentifier: rexBundleID)
    }),
      let rexCLI = rexCLI(in: rexApp)
    else { return false }

    guard
      let inspectResult = try? await runProcess(
        rexCLI, arguments: ["block", "inspect", "-s", blockID, blockID, "--json"]),
      inspectResult.exitCode == 0,
      let inspected = try? JSONDecoder().decode(BlockInspectResponse.self, from: inspectResult.stdout)
    else { return false }

    _ = try? await runProcess(
      rexCLI, arguments: ["focus", "-s", inspected.sessionID, blockID])
    await showInRex(
      RexTarget(sessionID: inspected.sessionID, windowID: inspected.block.windowID),
      rexApp: rexApp,
      rexCLI: rexCLI)
    return true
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
      enum CodingKeys: String, CodingKey {
        case windowID = "window_id"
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
    enum CodingKeys: String, CodingKey {
      case windowID = "window_id"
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
    command: [String]
  ) -> [String] {
    var args = [
      "window", "new",
      "-s", sessionID,
      "-c", folder.path,
      "--shell=none",
      "--json",
    ]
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
    command: [String]
  ) -> [String] {
    var args = [
      "new", axoSessionLabel,
      "-c", folder.path,
      "--shell=none",
      "--json",
    ]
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
    guard let list = try? JSONDecoder().decode(SessionListResponse.self, from: data) else {
      return nil
    }
    return list.sessions.first { $0.label == axoSessionLabel }?.sessionID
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

  private static func findAxoSessionID(rexCLI: URL) async throws -> String? {
    let result = try await runProcess(rexCLI, arguments: ["session", "ls", "--json"])
    guard result.exitCode == 0 else { return nil }
    return findAxoSessionID(in: result.stdout)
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
