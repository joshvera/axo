import AxoProtocol
import Foundation
import XCTest

@testable import AxoMac

final class HarnessHookInstallerTests: XCTestCase {
  func testInstallAndTogglePerHarnessPreservesUserSettings() throws {
    let tempHome = FileManager.default.temporaryDirectory
      .appendingPathComponent("axo-hooks-test-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: tempHome, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: tempHome) }

    let claudeDir = tempHome.appendingPathComponent(".claude")
    try FileManager.default.createDirectory(at: claudeDir, withIntermediateDirectories: true)
    let seed = #"{"theme":"dark","hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo user"}]}]}}"#
    try seed.write(
      to: claudeDir.appendingPathComponent("settings.json"),
      atomically: true,
      encoding: .utf8)

    for harness in HarnessHookInstaller.supportedHarnesses {
      try HarnessHookInstaller.setEnabled(true, for: harness, home: tempHome, axod: "/usr/local/bin/axod")
      try HarnessHookInstaller.setEnabled(true, for: harness, home: tempHome, axod: "/usr/local/bin/axod")
      XCTAssertTrue(HarnessHookInstaller.isEnabled(for: harness, home: tempHome))
    }

    // Disabling one harness leaves the others enabled and preserves user's Claude hook.
    try HarnessHookInstaller.setEnabled(false, for: .claudeCode, home: tempHome, axod: "/usr/local/bin/axod")
    XCTAssertFalse(HarnessHookInstaller.isEnabled(for: .claudeCode, home: tempHome))
    XCTAssertTrue(HarnessHookInstaller.isEnabled(for: .agy, home: tempHome))
    XCTAssertTrue(HarnessHookInstaller.isEnabled(for: .codex, home: tempHome))

    let claudeData = try Data(contentsOf: claudeDir.appendingPathComponent("settings.json"))
    let claudeJSON = try JSONSerialization.jsonObject(with: claudeData) as! [String: Any]
    XCTAssertEqual(claudeJSON["theme"] as? String, "dark")
    let stopEntries = ((claudeJSON["hooks"] as? [String: Any])?["Stop"] as? [[String: Any]]) ?? []
    XCTAssertEqual(stopEntries.count, 1)
  }
}
