import AppKit
import AxoDaemonManager
import AxoProtocol
import Carbon.HIToolbox
import SwiftUI

struct GeneralSettingsView: View {
  var daemon: DaemonController
  let settingsClient: AxodSettingsClient?
  var sleepPrevention: SleepPreventionController
  var upgrades: AppUpgradeModel = .shared
  @State private var isConfirmingRestart = false

  var body: some View {
    Form {
      CLICommandSettingsSection(installation: CLICommandInstallation.shared)

      AppUpdateSettingsSection(automatic: upgrades.automatic, canCheck: upgrades.phase == .idle,
        setEnabled: upgrades.setAutomaticUpdates, check: { upgrades.checkForUpdates() })

      QuickOpenShortcutSettings()

      AssistantShortcutSettings()

      Section("Power") {
        Toggle(
          "Prevent sleep while Axo is running",
          isOn: Binding(
            get: { sleepPrevention.isEnabled },
            set: { sleepPrevention.setEnabled($0) }
          )
        )
        Text("Prevents idle system sleep. Manual sleep and closing the lid are unaffected.")
          .font(.caption)
          .foregroundStyle(.secondary)
      }

      DaemonCommandSettingSection(setting: .shell, daemon: daemon, client: settingsClient)

      Section("axod") {
        LabeledContent("Daemon status", value: daemon.status.settingsTitle)

        switch daemon.status {
        case .disabled:
          Button("Enable axod") {
            daemon.enableDaemon()
          }
        case .requiresApproval:
          Button("Open Login Items Settings") {
            daemon.openLoginItemsSettings()
          }
          Button("Check Status") {
            daemon.startIfNeeded()
          }
        case .newerDaemonRunning, .appUpdateRequired:
          Button("Update Axo…") { AppUpgradeModel.shared.checkForUpdates() }
        case .failed:
          Button("Retry daemon") {
            daemon.startIfNeeded()
          }
          Button("Restart axod…", role: .destructive) {
            isConfirmingRestart = true
          }
          .confirmationDialog(
            "Restart axod?", isPresented: $isConfirmingRestart, titleVisibility: .visible
          ) {
            Button("Restart axod", role: .destructive) { daemon.restartDaemon() }
          } message: {
            Text("Restarting stops every running shell and Pi process. Pi conversation histories are preserved.")
          }
          Button("Enable axod") {
            daemon.enableDaemon()
          }
        case .starting, .running, .updating:
          EmptyView()
        }
      }
    }
    .formStyle(.grouped)
    .scrollIndicators(.visible)
    .scrollIndicatorsFlash(onAppear: true)
  }
}

private struct QuickOpenShortcutSettings: View {
  private let quickOpen = QuickOpen.shared
  @State private var isRecording = false
  @State private var validationHint: String?
  @State private var keyMonitor: Any?

  var body: some View {
    Section("Quick Open") {
      LabeledContent("Open Sessions shortcut") {
        HStack(spacing: 8) {
          if isRecording {
            Button("Type shortcut…") { stopRecording() }
              .buttonStyle(.borderedProminent)
              .controlSize(.small)
          } else {
            Button(quickOpen.shortcut?.displayString ?? "Off") { startRecording() }
              .buttonStyle(.bordered)
              .controlSize(.small)
          }

          if quickOpen.shortcut != .default {
            Button("Reset") {
              stopRecording()
              validationHint = nil
              quickOpen.setShortcut(.default)
            }
            .buttonStyle(.borderless)
            .controlSize(.small)
          }

          if quickOpen.shortcut != nil {
            Button("Clear") {
              stopRecording()
              validationHint = nil
              quickOpen.setShortcut(nil)
            }
            .buttonStyle(.borderless)
            .controlSize(.small)
          }
        }
      }

      if isRecording {
        Text(
          validationHint
            ?? "Press a key combination with ⌘, ⌥, or ⌃ (or a function key). Press Escape to cancel."
        )
        .font(.caption)
        .foregroundStyle(validationHint == nil ? .secondary : Color.orange)
      } else if quickOpen.registrationFailed, let shortcut = quickOpen.shortcut {
        Text(
          "Couldn’t register \(shortcut.displayString). Another app or macOS shortcut may already use it."
        )
        .font(.caption)
        .foregroundStyle(.orange)
      } else {
        Text(
          "Opens the Sessions panel from any app. Works without Accessibility or Input Monitoring."
        )
        .font(.caption)
        .foregroundStyle(.secondary)
      }
    }
    .onDisappear { stopRecording() }
  }

  private func startRecording() {
    guard !isRecording else { return }
    isRecording = true
    validationHint = nil
    quickOpen.setRecording(true)
    keyMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { event in
      MainActor.assumeIsolated {
        let bareMods = event.modifierFlags.intersection([.command, .option, .control, .shift])
        if Int(event.keyCode) == kVK_Escape && bareMods.isEmpty {
          stopRecording()
          return
        }
        if let recorded = QuickOpenShortcut.from(event: event) {
          validationHint = nil
          quickOpen.setShortcut(recorded)
          stopRecording()
        } else {
          validationHint = "Include ⌘, ⌥, or ⌃ (or use a function key). Press Escape to cancel."
        }
      }
      return nil
    }
  }

  private func stopRecording() {
    if let monitor = keyMonitor {
      NSEvent.removeMonitor(monitor)
      keyMonitor = nil
    }
    if isRecording {
      isRecording = false
      quickOpen.setRecording(false)
    }
  }
}

private struct AssistantShortcutSettings: View {
  private let shortcut = AssistantShortcut.shared
  @AppStorage(AxoPreferenceKey.assistantAttachVoice) private var attachVoice = true

  var body: some View {
    Section("Ask Axo") {
      Picker("Voice shortcut", selection: Binding(get: { shortcut.key }, set: shortcut.setKey)) {
        ForEach(AssistantTalkKey.allCases, id: \.self) { key in
          Text(key.title).tag(key)
        }
      }
      if shortcut.key != .off {
        Text("Hold the key by itself to talk and release to send. Double-tap to toggle hands-free open mic. Press Escape to cancel.")
          .font(.caption).foregroundStyle(.secondary)
        Toggle("Include voice recording", isOn: $attachVoice)
        Text(attachVoice
          ? "The assistant session saves your recording as an attachment alongside the transcript. Audio support depends on the model."
          : "Only the transcript is sent to your assistant.")
          .font(.caption).foregroundStyle(.secondary)
        if !shortcut.global {
          LabeledContent {
            Button("Enable Input Monitoring…") { shortcut.requestAccess() }
          } label: {
            Text("Only active in Axo")
            Text("Allow Axo in Input Monitoring to use the shortcut in other apps.")
              .font(.caption).foregroundStyle(.secondary)
          }
        }
      }
    }
  }
}
