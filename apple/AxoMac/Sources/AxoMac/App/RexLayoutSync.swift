import AxoProtocol
import Foundation

/// Persists which Rex session (`session_id` + `label`) each Axo Session last lived in, so
/// reopening a closed Rex tab from Axo returns it to the user's chosen Rex session instead of
/// dumping it into the fallback `Axo` session.
@MainActor
final class RexPlacementStore {
  static let defaultsKey = "axo.rex.sessionPlacements.v1"

  private let defaults: UserDefaults
  private var placements: [String: TerminalLauncher.RexSessionPreference]

  init(defaults: UserDefaults = .standard) {
    self.defaults = defaults
    if let data = defaults.data(forKey: Self.defaultsKey),
      let decoded = try? JSONDecoder().decode(
        [String: TerminalLauncher.RexSessionPreference].self, from: data)
    {
      placements = decoded
    } else {
      placements = [:]
    }
  }

  func placement(for axoSessionID: String) -> TerminalLauncher.RexSessionPreference? {
    placements[axoSessionID]
  }

  func record(axoSessionID: String, rexSessionID: String, rexSessionLabel: String?) {
    guard !axoSessionID.isEmpty, !rexSessionID.isEmpty else { return }
    let effectiveLabel = rexSessionLabel ?? placements[axoSessionID]?.label
    let next = TerminalLauncher.RexSessionPreference(
      sessionID: rexSessionID, label: effectiveLabel)
    guard placements[axoSessionID] != next else { return }
    placements[axoSessionID] = next
    save()
  }

  func updateSessionLabel(rexSessionID: String, label: String?) {
    var changed = false
    for (axoID, pref) in placements where pref.sessionID == rexSessionID && pref.label != label {
      placements[axoID] = TerminalLauncher.RexSessionPreference(
        sessionID: rexSessionID, label: label)
      changed = true
    }
    if changed { save() }
  }

  private func save() {
    guard let data = try? JSONEncoder().encode(placements) else { return }
    defaults.set(data, forKey: Self.defaultsKey)
  }
}

/// Events decoded from `rex events --json` (newline-delimited JSON).
enum RexServerEvent: Equatable, Sendable {
  case sessionCreated(sessionID: String, label: String?)
  case sessionDestroyed(sessionID: String)
  case sessionLabelChanged(sessionID: String, label: String?)
  case windowCreated(sessionID: String, windowID: String, label: String?)
  case windowClosed(sessionID: String, windowID: String)
  case windowLabelChanged(sessionID: String, windowID: String, label: String)
  case blockCreated(sessionID: String, blockID: String)
  case blockClosed(sessionID: String, blockID: String)

  private struct Envelope: Decodable {
    let type: String
    let payload: Payload?

    struct Payload: Decodable {
      let session: SessionInfo?
      let sessionID: String?
      let event: InnerEvent?

      enum CodingKeys: String, CodingKey {
        case session
        case sessionID = "session_id"
        case event
      }
    }

    struct SessionInfo: Decodable {
      let sessionID: String
      let label: String?
      enum CodingKeys: String, CodingKey {
        case sessionID = "session_id"
        case label
      }
    }

    struct InnerEvent: Decodable {
      let type: String
      let payload: InnerPayload?
    }

    struct InnerPayload: Decodable {
      let windowID: String?
      let blockID: String?
      let label: String?
      enum CodingKeys: String, CodingKey {
        case windowID = "window_id"
        case blockID = "block_id"
        case label
      }
    }
  }

  static func parse(line data: Data) -> RexServerEvent? {
    guard let env = try? JSONDecoder().decode(Envelope.self, from: data),
      let payload = env.payload
    else { return nil }

    switch env.type {
    case "session_created":
      guard let session = payload.session else { return nil }
      return .sessionCreated(sessionID: session.sessionID, label: session.label)
    case "session_destroyed":
      guard let sessionID = payload.sessionID else { return nil }
      return .sessionDestroyed(sessionID: sessionID)
    case "session_event":
      guard let sessionID = payload.sessionID, let inner = payload.event else { return nil }
      let innerPayload = inner.payload
      switch inner.type {
      case "session_label_changed":
        return .sessionLabelChanged(sessionID: sessionID, label: innerPayload?.label)
      case "window_created":
        guard let windowID = innerPayload?.windowID else { return nil }
        return .windowCreated(
          sessionID: sessionID, windowID: windowID, label: innerPayload?.label)
      case "window_closed":
        guard let windowID = innerPayload?.windowID else { return nil }
        return .windowClosed(sessionID: sessionID, windowID: windowID)
      case "window_label_changed":
        guard let windowID = innerPayload?.windowID, let label = innerPayload?.label else {
          return nil
        }
        return .windowLabelChanged(sessionID: sessionID, windowID: windowID, label: label)
      case "block_created":
        guard let blockID = innerPayload?.blockID else { return nil }
        return .blockCreated(sessionID: sessionID, blockID: blockID)
      case "block_closed":
        guard let blockID = innerPayload?.blockID else { return nil }
        return .blockClosed(sessionID: sessionID, blockID: blockID)
      default:
        return nil
      }
    default:
      return nil
    }
  }
}

/// Keeps Axo Sessions and Rex windows synchronized without fighting manual layout changes in Rex:
/// - Tracks which Rex session each Axo Session lives in (across manual transfers and closures) so
///   reopening from Axo lands in the right Rex session.
/// - Syncs names bidirectionally between Axo (`displayName`) and Rex (`window_label_changed`).
@MainActor
final class RexLayoutSync {
  struct RexWindowLocation: Equatable, Sendable {
    let sessionID: String
    let windowID: String
  }

  let placementStore: RexPlacementStore

  private let currentAxoDisplayName: @MainActor (SessionID) -> String?
  private let renameAxoSession: @MainActor (SessionID, String) async -> Void
  private let renameRexWindow: @Sendable (String, String, String) async -> Bool

  /// Known Rex session labels (`rexSessionID -> label`).
  private var rexSessionLabels: [String: String] = [:]
  /// Live Rex window currently showing each Axo session (`axoSessionID -> location`).
  private var axoToRexWindow: [String: RexWindowLocation] = [:]
  /// Reverse index (`rexWindowID -> axoSessionID`), kept across transfers so `window_closed`
  /// followed immediately by `window_created` in another session preserves identity.
  private var windowToAxoSession: [String: String] = [:]
  /// Reverse index (`rexBlockID -> axoSessionID`), kept across transfers for the same reason.
  private var blockToAxoSession: [String: String] = [:]
  /// Last observed `displayName` from Axo's catalog (`axoSessionID -> displayName`).
  private var knownAxoNames: [String: String] = [:]
  /// Last name pushed in either direction (`axoSessionID -> name`) to break rename ping-pong.
  private var lastSyncedName: [String: String] = [:]

  private var streamTask: Task<Void, Never>?
  private var probeTask: Task<Void, Never>?
  private var activeProcess: Process?

  convenience init(sessions: SessionsModel, defaults: UserDefaults = .standard) {
    self.init(
      placementStore: RexPlacementStore(defaults: defaults),
      currentAxoDisplayName: { [weak sessions] id in sessions?.session(for: id)?.displayName },
      renameAxoSession: { [weak sessions] id, name in
        guard let client = sessions?.catalogClient else { return }
        _ = try? await client.renameSession(id, to: name)
      },
      renameRexWindow: { sessionID, windowID, label in
        await TerminalLauncher.renameRexWindow(
          sessionID: sessionID, windowID: windowID, label: label)
      })
  }

  init(
    placementStore: RexPlacementStore,
    currentAxoDisplayName: @escaping @MainActor (SessionID) -> String?,
    renameAxoSession: @escaping @MainActor (SessionID, String) async -> Void,
    renameRexWindow: @escaping @Sendable (String, String, String) async -> Bool
  ) {
    self.placementStore = placementStore
    self.currentAxoDisplayName = currentAxoDisplayName
    self.renameAxoSession = renameAxoSession
    self.renameRexWindow = renameRexWindow
  }

  func start() {
    guard streamTask == nil else { return }
    streamTask = Task { [weak self] in
      await self?.runLoop()
    }
  }

  func stop() {
    streamTask?.cancel()
    streamTask = nil
    probeTask?.cancel()
    probeTask = nil
    terminateActiveProcess()
  }

  func preferredRexSession(for axoSessionID: String) -> TerminalLauncher.RexSessionPreference? {
    placementStore.placement(for: axoSessionID)
  }

  /// Records a live attachment between an Axo Session and a Rex session/window/block.
  func recordAttachment(
    axoSessionID: String,
    rexSessionID: String,
    rexSessionLabel: String? = nil,
    windowID: String?,
    blockID: String?
  ) {
    guard !axoSessionID.isEmpty, !rexSessionID.isEmpty else { return }
    let label = rexSessionLabel ?? rexSessionLabels[rexSessionID]
    if let label {
      rexSessionLabels[rexSessionID] = label
    }
    placementStore.record(
      axoSessionID: axoSessionID, rexSessionID: rexSessionID, rexSessionLabel: label)
    if let windowID, !windowID.isEmpty {
      axoToRexWindow[axoSessionID] = RexWindowLocation(sessionID: rexSessionID, windowID: windowID)
      windowToAxoSession[windowID] = axoSessionID
    }
    if let blockID, !blockID.isEmpty {
      blockToAxoSession[blockID] = axoSessionID
    }
  }

  /// Synchronizes Axo Session renames (`displayName` changes) to their attached Rex windows.
  func syncSessionNames(_ sessions: [TerminalSession]) {
    for session in sessions {
      let id = session.id.rawValue
      let name = session.displayName
      guard let previous = knownAxoNames[id] else {
        knownAxoNames[id] = name
        continue
      }
      guard previous != name else { continue }
      knownAxoNames[id] = name

      if lastSyncedName[id] == name {
        continue
      }
      lastSyncedName[id] = name

      if let location = axoToRexWindow[id] {
        let rename = renameRexWindow
        Task {
          _ = await rename(location.sessionID, location.windowID, name)
        }
      }
    }
  }

  /// Applies a decoded Rex server event to the in-memory bindings, placement store, and
  /// Rex → Axo rename sync.
  func apply(_ event: RexServerEvent) {
    switch event {
    case .sessionCreated(let sessionID, let label):
      if let label {
        rexSessionLabels[sessionID] = label
        placementStore.updateSessionLabel(rexSessionID: sessionID, label: label)
      }

    case .sessionDestroyed(let sessionID):
      rexSessionLabels.removeValue(forKey: sessionID)
      axoToRexWindow = axoToRexWindow.filter { $0.value.sessionID != sessionID }

    case .sessionLabelChanged(let sessionID, let label):
      if let label {
        rexSessionLabels[sessionID] = label
      } else {
        rexSessionLabels.removeValue(forKey: sessionID)
      }
      placementStore.updateSessionLabel(rexSessionID: sessionID, label: label)

    case .blockCreated(let sessionID, let blockID):
      if let axoID = blockToAxoSession[blockID] {
        placementStore.record(
          axoSessionID: axoID, rexSessionID: sessionID, rexSessionLabel: rexSessionLabels[sessionID]
        )
      } else {
        scheduleDiscoveryProbe()
      }

    case .windowCreated(let sessionID, let windowID, _):
      if let axoID = windowToAxoSession[windowID] {
        axoToRexWindow[axoID] = RexWindowLocation(sessionID: sessionID, windowID: windowID)
        placementStore.record(
          axoSessionID: axoID, rexSessionID: sessionID, rexSessionLabel: rexSessionLabels[sessionID]
        )
      } else {
        scheduleDiscoveryProbe()
      }

    case .windowClosed(let sessionID, let windowID):
      if let axoID = windowToAxoSession[windowID],
        let current = axoToRexWindow[axoID],
        current.sessionID == sessionID && current.windowID == windowID
      {
        axoToRexWindow.removeValue(forKey: axoID)
      }

    case .blockClosed:
      break

    case .windowLabelChanged(_, let windowID, let rawLabel):
      guard let axoID = windowToAxoSession[windowID] else { return }
      guard let trimmed = Self.validUserTabLabel(rawLabel) else { return }
      if lastSyncedName[axoID] == trimmed { return }

      guard let sid = SessionID(rawValue: axoID) else { return }
      if currentAxoDisplayName(sid) == trimmed {
        lastSyncedName[axoID] = trimmed
        knownAxoNames[axoID] = trimmed
        return
      }
      lastSyncedName[axoID] = trimmed
      knownAxoNames[axoID] = trimmed
      let rename = renameAxoSession
      Task { @MainActor in
        await rename(sid, trimmed)
      }
    }
  }

  /// Filters out empty labels and Rex's auto-generated default window titles (`Window 89abcdef`).
  nonisolated static func validUserTabLabel(_ raw: String) -> String? {
    let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty, !trimmed.hasPrefix("-") else { return nil }
    if trimmed.hasPrefix("Window ") {
      let suffix = trimmed.dropFirst("Window ".count)
      if suffix.count >= 6, suffix.allSatisfy(\.isHexDigit) {
        return nil
      }
    }
    return trimmed
  }

  // MARK: - Live Rex discovery & event stream

  private func scheduleDiscoveryProbe() {
    probeTask?.cancel()
    probeTask = Task { [weak self] in
      try? await Task.sleep(for: .milliseconds(250))
      guard !Task.isCancelled else { return }
      await self?.discoverAttachedRexBlocks()
    }
  }

  private func discoverAttachedRexBlocks() async {
    let sessions = await TerminalLauncher.listRexSessions()
    for session in sessions {
      if let label = session.label {
        rexSessionLabels[session.sessionID] = label
        placementStore.updateSessionLabel(rexSessionID: session.sessionID, label: label)
      }
    }

    let bindings = await Task.detached(priority: .utility) {
      TerminalFocus.allRexSessionBindings()
    }.value

    for binding in bindings {
      guard !Task.isCancelled else { return }
      guard let location = await TerminalLauncher.inspectRexBlock(binding.blockID) else {
        continue
      }
      recordAttachment(
        axoSessionID: binding.sessionID,
        rexSessionID: location.sessionID,
        rexSessionLabel: rexSessionLabels[location.sessionID],
        windowID: location.windowID,
        blockID: location.blockID)
    }
  }

  private func runLoop() async {
    var backoffSeconds: UInt64 = 1
    while !Task.isCancelled {
      guard let rexCLI = await TerminalLauncher.installedRexCLI() else {
        try? await Task.sleep(for: .seconds(15))
        continue
      }

      await discoverAttachedRexBlocks()
      guard !Task.isCancelled else { break }

      let receivedEvents = await streamEvents(rexCLI: rexCLI)
      if receivedEvents {
        backoffSeconds = 1
      }
      guard !Task.isCancelled else { break }
      try? await Task.sleep(for: .seconds(backoffSeconds))
      backoffSeconds = min(backoffSeconds * 2, 15)
    }
  }

  private func streamEvents(rexCLI: URL) async -> Bool {
    let process = Process()
    process.executableURL = rexCLI
    process.arguments = ["events", "--json"]
    let stdout = Pipe()
    let stderr = Pipe()
    process.standardOutput = stdout
    process.standardError = stderr

    do {
      try process.run()
    } catch {
      return false
    }

    activeProcess = process
    defer {
      if activeProcess === process {
        activeProcess = nil
      }
      if process.isRunning {
        process.terminate()
      }
    }

    var receivedAny = false
    do {
      for try await line in stdout.fileHandleForReading.bytes.lines {
        if Task.isCancelled { break }
        receivedAny = true
        if let data = line.data(using: .utf8),
          let event = RexServerEvent.parse(line: data)
        {
          apply(event)
        }
      }
    } catch {
      // Stream ended or cancelled; runLoop will reconnect with backoff.
    }
    return receivedAny
  }

  private func terminateActiveProcess() {
    guard let process = activeProcess else { return }
    activeProcess = nil
    if process.isRunning {
      process.terminate()
    }
  }
}
