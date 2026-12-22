import AxoProtocol
import Foundation
import SwiftUI

/// Installs and toggles global lifecycle hooks for Rex-native harnesses (RFD0102):
/// - Claude Code (`~/.claude/settings.json` -> `axod hook claude`)
/// - Antigravity (`~/.gemini/config/hooks.json` -> `axod hook agy`)
/// - Codex (`~/.codex/config.toml` -> `notify = ["<axod>", "hook", "codex"]`)
enum HarnessHookInstaller {
  static let supportedHarnesses: [CodingAgent] = [.claudeCode, .agy, .codex]
  private static let claudeEvents = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionRequest",
    "Notification",
    "Stop",
    "StopFailure",
  ]

  static func axodPath() -> String {
    let bundled = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/axod").path
    if FileManager.default.isExecutableFile(atPath: bundled) {
      return bundled
    }
    return "/Applications/Axo.app/Contents/Helpers/axod"
  }

  /// Installs global hooks for all supported harnesses on first onboarding/install unless
  /// the user has already configured them or the installed `axod` predates `axod hook`.
  static func installDefaultsIfNeeded(
    home: URL = FileManager.default.homeDirectoryForCurrentUser,
    defaults: UserDefaults = .standard
  ) {
    let key = "axo.rex.defaultHooksInstalled.v1"
    guard !defaults.bool(forKey: key) else { return }
    let axod = axodPath()
    guard supportsHookSubcommand(axod: axod) else { return }
    for harness in supportedHarnesses {
      try? setEnabled(true, for: harness, home: home, axod: axod)
    }
    defaults.set(true, forKey: key)
  }

  /// Verifies that `axod` actually supports `axod hook` before writing global hook entries,
  /// preventing an older installed daemon from blocking Claude/agy/Codex sessions.
  static func supportsHookSubcommand(axod: String) -> Bool {
    guard FileManager.default.isExecutableFile(atPath: axod) else { return false }
    let process = Process()
    process.executableURL = URL(fileURLWithPath: axod)
    process.arguments = ["hook", "--help"]
    process.standardOutput = Pipe()
    process.standardError = Pipe()
    do {
      try process.run()
      process.waitUntilExit()
      return process.terminationStatus == 0
    } catch {
      return false
    }
  }

  static func isEnabled(
    for harness: CodingAgent,
    home: URL = FileManager.default.homeDirectoryForCurrentUser
  ) -> Bool {
    switch harness {
    case .claudeCode:
      guard let root = readJSONObject(at: claudeSettingsURL(home: home)),
        let hooks = root["hooks"] as? [String: Any],
        let start = hooks["SessionStart"] as? [[String: Any]]
      else { return false }
      return start.contains(where: isAxoClaudeHookEntry)
    case .agy:
      guard let root = readJSONObject(at: agyHooksURL(home: home)),
        let group = root["axo"] as? [String: Any]
      else { return false }
      return (group["enabled"] as? Bool) != false
    case .codex:
      guard let text = try? String(contentsOf: codexConfigURL(home: home), encoding: .utf8) else {
        return false
      }
      return text.split(separator: "\n").contains {
        $0.trimmingCharacters(in: .whitespaces).hasPrefix("notify")
          && $0.contains("\"hook\"")
          && $0.contains("\"codex\"")
      }
    case .pi, .opencode:
      return false
    }
  }

  static func setEnabled(
    _ enabled: Bool,
    for harness: CodingAgent,
    home: URL = FileManager.default.homeDirectoryForCurrentUser,
    axod: String = axodPath()
  ) throws {
    switch harness {
    case .claudeCode:
      let url = claudeSettingsURL(home: home)
      var root = readJSONObject(at: url) ?? [:]
      var hooks = (root["hooks"] as? [String: Any]) ?? [:]
      let cmd = "\(shellQuote(axod)) hook claude"
      let axoEntry: [String: Any] = [
        "hooks": [[
          "type": "command",
          "command": cmd,
          "timeout": 300,
        ]]
      ]
      for event in claudeEvents {
        var entries = (hooks[event] as? [[String: Any]]) ?? []
        entries.removeAll(where: isAxoClaudeHookEntry)
        if enabled { entries.append(axoEntry) }
        hooks[event] = entries
      }
      root["hooks"] = hooks
      try writeJSONObject(root, to: url)

    case .agy:
      let url = agyHooksURL(home: home)
      var root = readJSONObject(at: url) ?? [:]
      if enabled {
        let cmd = "\(shellQuote(axod)) hook agy"
        let flat: [[String: Any]] = [["type": "command", "command": cmd, "timeout": 30]]
        let grouped: [[String: Any]] = [[
          "matcher": "*",
          "hooks": flat,
        ]]
        root["axo"] = [
          "enabled": true,
          "SessionStart": flat,
          "PreInvocation": flat,
          "PreToolUse": grouped,
          "PostToolUse": grouped,
          "PostInvocation": flat,
          "Stop": flat,
        ]
      } else {
        root.removeValue(forKey: "axo")
      }
      try writeJSONObject(root, to: url)

    case .codex:
      let url = codexConfigURL(home: home)
      let existing = (try? String(contentsOf: url, encoding: .utf8)) ?? ""
      var lines = existing
        .components(separatedBy: .newlines)
        .filter { line in
          let trimmed = line.trimmingCharacters(in: .whitespaces)
          return !(trimmed.hasPrefix("notify") && trimmed.contains("\"hook\"") && trimmed.contains("\"codex\""))
        }
      if lines.last == "" { lines.removeLast() }
      if enabled {
        let hasOtherNotify = lines.contains {
          $0.trimmingCharacters(in: .whitespaces).hasPrefix("notify")
            && $0.contains("=")
        }
        if hasOtherNotify {
          throw NSError(
            domain: "AxoHarnessHooks",
            code: 1,
            userInfo: [
              NSLocalizedDescriptionKey:
                "~/.codex/config.toml already defines a `notify` command; Codex tabs are still auto-discovered via Rex."
            ])
        }
        let escaped = axod.replacingOccurrences(of: "\\", with: "\\\\")
          .replacingOccurrences(of: "\"", with: "\\\"")
        lines.insert("notify = [\"\(escaped)\", \"hook\", \"codex\"]", at: 0)
      }
      try FileManager.default.createDirectory(
        at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
      let content = lines.isEmpty ? "" : lines.joined(separator: "\n") + "\n"
      try content.write(to: url, atomically: true, encoding: .utf8)

    case .pi, .opencode:
      break
    }
  }

  private static func claudeSettingsURL(home: URL) -> URL {
    if let dir = ProcessInfo.processInfo.environment["CLAUDE_CONFIG_DIR"], dir.hasPrefix("/") {
      return URL(fileURLWithPath: dir).appendingPathComponent("settings.json")
    }
    return home.appendingPathComponent(".claude/settings.json")
  }

  private static func agyHooksURL(home: URL) -> URL {
    home.appendingPathComponent(".gemini/config/hooks.json")
  }

  private static func codexConfigURL(home: URL) -> URL {
    if let dir = ProcessInfo.processInfo.environment["CODEX_HOME"], dir.hasPrefix("/") {
      return URL(fileURLWithPath: dir).appendingPathComponent("config.toml")
    }
    return home.appendingPathComponent(".codex/config.toml")
  }

  private static func readJSONObject(at url: URL) -> [String: Any]? {
    guard let data = try? Data(contentsOf: url), !data.isEmpty,
      let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
    else { return nil }
    return obj
  }

  private static func writeJSONObject(_ object: [String: Any], to url: URL) throws {
    try FileManager.default.createDirectory(
      at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    let data = try JSONSerialization.data(
      withJSONObject: object, options: [.prettyPrinted, .sortedKeys])
    var output = data
    output.append(UInt8(ascii: "\n"))
    try output.write(to: url, options: .atomic)
  }

  private static func isAxoClaudeHookEntry(_ entry: [String: Any]) -> Bool {
    guard let hooks = entry["hooks"] as? [[String: Any]] else { return false }
    return hooks.contains { ($0["command"] as? String)?.contains("hook claude") == true }
  }

  private static func shellQuote(_ path: String) -> String {
    let safe = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "/._-"))
    if path.unicodeScalars.allSatisfy(safe.contains) { return path }
    return "'\(path.replacingOccurrences(of: "'", with: "'\\''"))'"
  }
}

/// Settings toggles for per-harness Rex auto-adoption & approval hooks (RFD0102).
struct HarnessHooksSettingsSection: View {
  @State private var enabledState: [CodingAgent: Bool] = [:]
  @State private var errorMessage: String?

  var body: some View {
    Section("Rex Agent Hooks") {
      ForEach(HarnessHookInstaller.supportedHarnesses) { harness in
        Toggle(
          harness.displayName,
          isOn: Binding(
            get: { enabledState[harness] ?? HarnessHookInstaller.isEnabled(for: harness) },
            set: { next in
              do {
                try HarnessHookInstaller.setEnabled(next, for: harness)
                enabledState[harness] = next
                errorMessage = nil
              } catch {
                errorMessage = error.localizedDescription
              }
            }
          )
        )
      }
      Text(
        "Automatically registers agents you start inside Rex tabs and routes supported approval prompts to Axo."
      )
      .font(.caption)
      .foregroundStyle(.secondary)
      if let errorMessage {
        Text(errorMessage).font(.caption).foregroundStyle(.red)
      }
    }
    .onAppear {
      for harness in HarnessHookInstaller.supportedHarnesses {
        enabledState[harness] = HarnessHookInstaller.isEnabled(for: harness)
      }
    }
  }
}
