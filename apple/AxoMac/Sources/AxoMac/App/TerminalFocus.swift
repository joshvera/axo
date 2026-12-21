import AppKit
import Darwin

/// Brings forward the terminal window already showing a Session, instead of opening another.
///
/// Axod knows which `axo` processes are attached to a Session (`axo.terminal.clients`).
/// - For processes running inside Rex (which sets `REX_BLOCK` in the pane's environment, while
///   spawning shells under its background server rather than `Rex.app`), Axo focuses that Rex
///   block and selects its session/window in Rex.
/// - For any other terminal app (Ghostty, Terminal, iTerm, etc.), the window belongs to the
///   nearest ancestor that is a running GUI application.
@MainActor
enum TerminalFocus {
  /// How far up a process's ancestry an application is looked for. A terminal, a login shell
  /// and a shell or two is typical.
  static let maxAncestry = 16

  /// The application owning `process`: the nearest ancestor (or itself) that `application`
  /// recognizes, never past launchd.
  static func application<App>(
    owning process: pid_t,
    parent: (pid_t) -> pid_t? = TerminalFocus.parent(of:),
    application: (pid_t) -> App?
  ) -> App? {
    var current = process
    for _ in 0..<maxAncestry {
      guard current > 1 else { return nil }
      if let app = application(current) { return app }
      guard let next = parent(current), next != current else { return nil }
      current = next
    }
    return nil
  }

  /// Activates the terminal of the most recently attached of `processes`; false if none has one
  /// (the caller opens a new terminal).
  ///
  /// When `sessionID` is provided and no `axo.terminal.clients` process matched (for example,
  /// a Codex session attached directly via `codex --remote`, which does not hold `attach.sock`),
  /// scans same-user processes for a Rex block belonging to `sessionID` across any Rex session.
  /// When a Rex block is focused, invokes `onFocusedRexBlock` with its live `(sessionID, windowID, blockID)`.
  static func bringForward(
    _ processes: [pid_t],
    sessionID: String? = nil,
    onFocusedRexBlock: (@MainActor (TerminalLauncher.RexBlockLocation) -> Void)? = nil
  ) async -> Bool {
    for process in processes.reversed() {
      if let blockID = environmentVariable("REX_BLOCK", of: process),
        !blockID.isEmpty,
        let location = await TerminalLauncher.focusRexBlockLocation(blockID)
      {
        onFocusedRexBlock?(location)
        return true
      }
      guard
        let app = application(owning: process, application: terminalApplication(_:)),
        !app.isTerminated
      else { continue }
      app.unhide()
      if app.activate(from: .current, options: [.activateAllWindows]) { return true }
    }
    if let sessionID, !sessionID.isEmpty {
      for blockID in rexBlocks(forSession: sessionID).reversed() {
        if let location = await TerminalLauncher.focusRexBlockLocation(blockID) {
          onFocusedRexBlock?(location)
          return true
        }
      }
    }
    return false
  }

  /// A live binding between an Axo Session ID and the Rex block (`REX_BLOCK`) running an attached
  /// client for it.
  struct RexSessionBinding: Equatable, Sendable {
    let sessionID: String
    let blockID: String
  }

  /// Finds `REX_BLOCK` values of same-user processes attached to `sessionID`, regardless of which
  /// Rex session owns the block.
  static func rexBlocks(forSession sessionID: String) -> [String] {
    allRexSessionBindings()
      .filter { $0.sessionID == sessionID }
      .map(\.blockID)
  }

  /// Scans same-user processes for every `(axoSessionID, rexBlockID)` pair currently running
  /// inside Rex.
  nonisolated static func allRexSessionBindings() -> [RexSessionBinding] {
    var mib: [Int32] = [CTL_KERN, KERN_PROC, KERN_PROC_UID, Int32(getuid())]
    var size = 0
    guard sysctl(&mib, u_int(mib.count), nil, &size, nil, 0) == 0, size > 0 else { return [] }
    let count = size / MemoryLayout<kinfo_proc>.stride
    var procs = [kinfo_proc](repeating: kinfo_proc(), count: count)
    guard sysctl(&mib, u_int(mib.count), &procs, &size, nil, 0) == 0, size > 0 else { return [] }
    let actualCount = size / MemoryLayout<kinfo_proc>.stride
    var seen = Set<String>()
    var bindings: [RexSessionBinding] = []
    for index in 0..<actualCount {
      let pid = procs[index].kp_proc.p_pid
      guard pid > 1, pid != getpid() else { continue }
      guard let data = procArgs2(of: pid) else { continue }
      guard let blockID = parseEnvironmentVariable("REX_BLOCK", fromProcArgs2: data),
        !blockID.isEmpty,
        let sessionID = parseAxoSessionID(fromProcArgs2: data),
        !sessionID.isEmpty,
        seen.insert("\(sessionID)|\(blockID)").inserted
      else { continue }
      bindings.append(RexSessionBinding(sessionID: sessionID, blockID: blockID))
    }
    return bindings
  }

  /// A running app with a user interface, other than Axo itself.
  private static func terminalApplication(_ pid: pid_t) -> NSRunningApplication? {
    guard pid != getpid(), let app = NSRunningApplication(processIdentifier: pid),
      app.activationPolicy == .regular
    else { return nil }
    return app
  }

  /// The parent of `pid`, if it is still running.
  static func parent(of pid: pid_t) -> pid_t? {
    var info = kinfo_proc()
    var size = MemoryLayout<kinfo_proc>.stride
    var name: [Int32] = [CTL_KERN, KERN_PROC, KERN_PROC_PID, pid]
    guard sysctl(&name, u_int(name.count), &info, &size, nil, 0) == 0, size > 0 else { return nil }
    return info.kp_eproc.e_ppid
  }

  /// Reads an environment variable from a same-user process via `KERN_PROCARGS2`.
  static func environmentVariable(_ name: String, of pid: pid_t) -> String? {
    guard let buffer = procArgs2(of: pid) else { return nil }
    return parseEnvironmentVariable(name, fromProcArgs2: buffer)
  }

  /// Reads raw `KERN_PROCARGS2` bytes for a same-user process.
  nonisolated private static func procArgs2(of pid: pid_t) -> Data? {
    guard pid > 1 else { return nil }
    var mib: [Int32] = [CTL_KERN, KERN_PROCARGS2, pid]
    var size = 0
    guard sysctl(&mib, u_int(mib.count), nil, &size, nil, 0) == 0, size > 0 else { return nil }
    var buffer = Data(count: size)
    let result = buffer.withUnsafeMutableBytes { ptr -> Int32 in
      sysctl(&mib, u_int(mib.count), ptr.baseAddress, &size, nil, 0)
    }
    guard result == 0, size > 0 else { return nil }
    if size < buffer.count {
      buffer.removeSubrange(size..<buffer.count)
    }
    return buffer
  }

  /// Extracts the Axo Session ID associated with a process from its `KERN_PROCARGS2` buffer.
  /// Checks `AXO_SESSION_ID` in the environment first, then falls back to known CLI invocations:
  /// - `axo attach <session-id>`
  /// - `codex --remote unix://.../pi-sessions/<session-id>.codex.sock ...`
  nonisolated static func parseAxoSessionID(fromProcArgs2 data: Data) -> String? {
    if let envID = parseEnvironmentVariable("AXO_SESSION_ID", fromProcArgs2: data),
      !envID.isEmpty
    {
      return envID
    }
    return parseAxoSessionID(fromArguments: parseArguments(fromProcArgs2: data))
  }

  /// Extracts the Axo Session ID from a process's `argv` array.
  nonisolated static func parseAxoSessionID(fromArguments args: [String]) -> String? {
    guard let program = args.first else { return nil }
    let binary = URL(fileURLWithPath: program).lastPathComponent

    if binary == "axo" {
      if let attachIndex = args.firstIndex(of: "attach"), attachIndex + 1 < args.count {
        let candidate = args[attachIndex + 1]
        if !candidate.isEmpty, !candidate.hasPrefix("-") {
          return candidate
        }
      }
    }

    for arg in args.dropFirst() {
      guard let range = arg.range(of: "/pi-sessions/"),
        arg.hasSuffix(".codex.sock")
      else { continue }
      let suffix = arg[range.upperBound...]
      let id = String(suffix.dropLast(".codex.sock".count))
      if !id.isEmpty, !id.contains("/") {
        return id
      }
    }
    return nil
  }

  /// Parses `argv` from a `KERN_PROCARGS2` buffer.
  nonisolated static func parseArguments(fromProcArgs2 data: Data) -> [String] {
    let intSize = MemoryLayout<Int32>.size
    guard data.count >= intSize else { return [] }
    let argc: Int32 = data.withUnsafeBytes { $0.loadUnaligned(as: Int32.self) }
    guard argc > 0 else { return [] }

    let bytes = [UInt8](data)
    var i = intSize
    while i < bytes.count, bytes[i] != 0 { i += 1 }
    while i < bytes.count, bytes[i] == 0 { i += 1 }

    var args: [String] = []
    args.reserveCapacity(Int(argc))
    var remainingArgs = Int(argc)
    while remainingArgs > 0, i < bytes.count {
      let start = i
      while i < bytes.count, bytes[i] != 0 { i += 1 }
      if let arg = String(bytes: bytes[start..<i], encoding: .utf8) {
        args.append(arg)
      }
      if i < bytes.count { i += 1 }
      remainingArgs -= 1
    }
    return args
  }

  /// Parses `KERN_PROCARGS2` bytes (`argc`, `exec_path`, `\0` padding, `argv`, `envp`).
  nonisolated static func parseEnvironmentVariable(_ name: String, fromProcArgs2 data: Data) -> String? {
    let intSize = MemoryLayout<Int32>.size
    guard data.count >= intSize else { return nil }
    let argc: Int32 = data.withUnsafeBytes { $0.loadUnaligned(as: Int32.self) }
    guard argc >= 0 else { return nil }

    let bytes = [UInt8](data)
    var i = intSize

    // 1. Skip exec_path up to its terminating NUL.
    while i < bytes.count, bytes[i] != 0 { i += 1 }
    // 2. Skip NUL padding between exec_path and argv[0].
    while i < bytes.count, bytes[i] == 0 { i += 1 }

    // 3. Skip argc NUL-terminated argument strings.
    var remainingArgs = Int(argc)
    while remainingArgs > 0, i < bytes.count {
      while i < bytes.count, bytes[i] != 0 { i += 1 }
      guard i < bytes.count else { return nil }
      i += 1
      remainingArgs -= 1
    }

    // 4. Scan NUL-terminated KEY=VALUE environment strings until an empty string or end.
    let prefix = "\(name)="
    while i < bytes.count {
      if bytes[i] == 0 { break }
      let start = i
      while i < bytes.count, bytes[i] != 0 { i += 1 }
      if let entry = String(bytes: bytes[start..<i], encoding: .utf8),
        entry.hasPrefix(prefix)
      {
        return String(entry.dropFirst(prefix.count))
      }
      if i < bytes.count { i += 1 }
    }
    return nil
  }
}
