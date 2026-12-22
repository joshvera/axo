import AppKit
import Carbon.HIToolbox
import Foundation

/// A system-wide Carbon hot key binding for opening the Quick Open Sessions panel.
struct QuickOpenShortcut: Codable, Equatable, Sendable {
  let keyCode: UInt32
  let carbonModifiers: UInt32

  static let `default` = QuickOpenShortcut(
    keyCode: UInt32(kVK_Space),
    carbonModifiers: UInt32(optionKey)
  )

  /// Allowed Carbon modifier mask (Control, Option, Shift, Command).
  static let supportedCarbonModifiers: UInt32 =
    UInt32(controlKey | optionKey | shiftKey | cmdKey)

  /// Modifiers that can safely anchor a non-function global hot key.
  static let primaryCarbonModifiers: UInt32 =
    UInt32(controlKey | optionKey | cmdKey)

  init(keyCode: UInt32, carbonModifiers: UInt32) {
    self.keyCode = keyCode
    self.carbonModifiers = carbonModifiers & Self.supportedCarbonModifiers
  }

  /// Converts an AppKit key-down event into a valid global hot key, or returns `nil` if the
  /// key combination is not safe to bind globally (e.g. a plain letter or bare Shift+letter).
  static func from(event: NSEvent) -> QuickOpenShortcut? {
    from(keyCode: UInt32(event.keyCode), modifierFlags: event.modifierFlags)
  }

  static func from(keyCode: UInt32, modifierFlags: NSEvent.ModifierFlags) -> QuickOpenShortcut? {
    guard !Self.isModifierKey(keyCode) else { return nil }
    let carbon = Self.carbonModifiers(from: modifierFlags)
    guard Self.isValid(keyCode: keyCode, carbonModifiers: carbon) else { return nil }
    return QuickOpenShortcut(keyCode: keyCode, carbonModifiers: carbon)
  }

  static func isValid(keyCode: UInt32, carbonModifiers: UInt32) -> Bool {
    guard !isModifierKey(keyCode) else { return false }
    let masked = carbonModifiers & supportedCarbonModifiers
    if isFunctionKey(keyCode) {
      return true
    }
    return (masked & primaryCarbonModifiers) != 0
  }

  static func carbonModifiers(from flags: NSEvent.ModifierFlags) -> UInt32 {
    var carbon: UInt32 = 0
    if flags.contains(.control) { carbon |= UInt32(controlKey) }
    if flags.contains(.option) { carbon |= UInt32(optionKey) }
    if flags.contains(.shift) { carbon |= UInt32(shiftKey) }
    if flags.contains(.command) { carbon |= UInt32(cmdKey) }
    return carbon
  }

  /// Human-readable macOS shortcut label (e.g. `⌥Space`, `⌃⌘K`).
  var displayString: String {
    var result = ""
    if carbonModifiers & UInt32(controlKey) != 0 { result.append("⌃") }
    if carbonModifiers & UInt32(optionKey) != 0 { result.append("⌥") }
    if carbonModifiers & UInt32(shiftKey) != 0 { result.append("⇧") }
    if carbonModifiers & UInt32(cmdKey) != 0 { result.append("⌘") }
    result.append(Self.keyDisplayName(for: keyCode))
    return result
  }

  // MARK: - Persistence

  private struct StoredValue: Codable {
    var disabled: Bool?
    var keyCode: UInt32?
    var carbonModifiers: UInt32?
  }

  /// Loads the persisted shortcut. Missing or invalid data falls back to `.default` (`⌥Space`);
  /// an explicit disabled record returns `nil`.
  static func load(from defaults: UserDefaults = .standard) -> QuickOpenShortcut? {
    guard let data = defaults.data(forKey: AxoPreferenceKey.quickOpenShortcut),
      let stored = try? JSONDecoder().decode(StoredValue.self, from: data)
    else {
      return .default
    }
    if stored.disabled == true {
      return nil
    }
    guard let keyCode = stored.keyCode,
      let carbonModifiers = stored.carbonModifiers,
      isValid(keyCode: keyCode, carbonModifiers: carbonModifiers)
    else {
      return .default
    }
    return QuickOpenShortcut(keyCode: keyCode, carbonModifiers: carbonModifiers)
  }

  static func save(_ shortcut: QuickOpenShortcut?, to defaults: UserDefaults = .standard) {
    let payload: StoredValue
    if let shortcut {
      payload = StoredValue(
        disabled: false, keyCode: shortcut.keyCode, carbonModifiers: shortcut.carbonModifiers)
    } else {
      payload = StoredValue(disabled: true, keyCode: nil, carbonModifiers: nil)
    }
    guard let data = try? JSONEncoder().encode(payload) else { return }
    defaults.set(data, forKey: AxoPreferenceKey.quickOpenShortcut)
  }

  // MARK: - Key helpers

  private static func isModifierKey(_ keyCode: UInt32) -> Bool {
    switch Int(keyCode) {
    case kVK_Command, kVK_RightCommand, kVK_Shift, kVK_RightShift,
      kVK_Option, kVK_RightOption, kVK_Control, kVK_RightControl,
      kVK_CapsLock, kVK_Function:
      return true
    default:
      return false
    }
  }

  private static func isFunctionKey(_ keyCode: UInt32) -> Bool {
    switch Int(keyCode) {
    case kVK_F1, kVK_F2, kVK_F3, kVK_F4, kVK_F5, kVK_F6, kVK_F7, kVK_F8,
      kVK_F9, kVK_F10, kVK_F11, kVK_F12, kVK_F13, kVK_F14, kVK_F15, kVK_F16,
      kVK_F17, kVK_F18, kVK_F19, kVK_F20:
      return true
    default:
      return false
    }
  }

  static func keyDisplayName(for keyCode: UInt32) -> String {
    switch Int(keyCode) {
    case kVK_Space: return "Space"
    case kVK_Return: return "↩"
    case kVK_Tab: return "⇥"
    case kVK_Delete: return "⌫"
    case kVK_ForwardDelete: return "⌦"
    case kVK_Escape: return "⎋"
    case kVK_UpArrow: return "↑"
    case kVK_DownArrow: return "↓"
    case kVK_LeftArrow: return "←"
    case kVK_RightArrow: return "→"
    case kVK_Home: return "↖"
    case kVK_End: return "↘"
    case kVK_PageUp: return "⇞"
    case kVK_PageDown: return "⇟"
    case kVK_F1: return "F1"
    case kVK_F2: return "F2"
    case kVK_F3: return "F3"
    case kVK_F4: return "F4"
    case kVK_F5: return "F5"
    case kVK_F6: return "F6"
    case kVK_F7: return "F7"
    case kVK_F8: return "F8"
    case kVK_F9: return "F9"
    case kVK_F10: return "F10"
    case kVK_F11: return "F11"
    case kVK_F12: return "F12"
    case kVK_F13: return "F13"
    case kVK_F14: return "F14"
    case kVK_F15: return "F15"
    case kVK_F16: return "F16"
    case kVK_F17: return "F17"
    case kVK_F18: return "F18"
    case kVK_F19: return "F19"
    case kVK_F20: return "F20"
    case kVK_ANSI_A: return "A"
    case kVK_ANSI_B: return "B"
    case kVK_ANSI_C: return "C"
    case kVK_ANSI_D: return "D"
    case kVK_ANSI_E: return "E"
    case kVK_ANSI_F: return "F"
    case kVK_ANSI_G: return "G"
    case kVK_ANSI_H: return "H"
    case kVK_ANSI_I: return "I"
    case kVK_ANSI_J: return "J"
    case kVK_ANSI_K: return "K"
    case kVK_ANSI_L: return "L"
    case kVK_ANSI_M: return "M"
    case kVK_ANSI_N: return "N"
    case kVK_ANSI_O: return "O"
    case kVK_ANSI_P: return "P"
    case kVK_ANSI_Q: return "Q"
    case kVK_ANSI_R: return "R"
    case kVK_ANSI_S: return "S"
    case kVK_ANSI_T: return "T"
    case kVK_ANSI_U: return "U"
    case kVK_ANSI_V: return "V"
    case kVK_ANSI_W: return "W"
    case kVK_ANSI_X: return "X"
    case kVK_ANSI_Y: return "Y"
    case kVK_ANSI_Z: return "Z"
    case kVK_ANSI_0: return "0"
    case kVK_ANSI_1: return "1"
    case kVK_ANSI_2: return "2"
    case kVK_ANSI_3: return "3"
    case kVK_ANSI_4: return "4"
    case kVK_ANSI_5: return "5"
    case kVK_ANSI_6: return "6"
    case kVK_ANSI_7: return "7"
    case kVK_ANSI_8: return "8"
    case kVK_ANSI_9: return "9"
    case kVK_ANSI_Minus: return "-"
    case kVK_ANSI_Equal: return "="
    case kVK_ANSI_LeftBracket: return "["
    case kVK_ANSI_RightBracket: return "]"
    case kVK_ANSI_Backslash: return "\\"
    case kVK_ANSI_Semicolon: return ";"
    case kVK_ANSI_Quote: return "'"
    case kVK_ANSI_Comma: return ","
    case kVK_ANSI_Period: return "."
    case kVK_ANSI_Slash: return "/"
    case kVK_ANSI_Grave: return "`"
    default: return "Key(\(keyCode))"
    }
  }
}
