import QtQuick
import Quickshell
import Quickshell.Io
import qs.Ui

// netkvm: shows where keyboard and mouse currently go. The sender
// (systemd user unit netkvm.service) writes $XDG_RUNTIME_DIR/netkvm.json
// on every change and removes it on exit, so no polling is needed.
//
// Left click: switch PC ↔ Mac (or start the service if it isn't running).
// Right click: start / stop the service.
BarWidget {
  id: root
  moduleName: "leo.netkvm"

  // nf-md-keyboard (U+F030C), nf-md-apple (U+F0035)
  readonly property string keyboardGlyph: "\u{F030C}"
  readonly property string appleGlyph: "\u{F0035}"

  readonly property string statePath: Quickshell.env("XDG_RUNTIME_DIR") + "/netkvm.json"
  property var state: null

  readonly property bool running: state !== null
  readonly property bool connected: running && state.connected === true
  readonly property bool remote: connected && state.remote === true

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  FileView {
    path: root.statePath
    watchChanges: true
    printErrors: false
    onFileChanged: reload()
    onLoaded: {
      try { root.state = JSON.parse(text()) } catch (e) { root.state = null }
    }
    onLoadFailed: root.state = null
  }

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: root.remote ? root.appleGlyph : root.keyboardGlyph
    active: root.remote
    opacity: root.connected ? 1.0 : 0.4
    tooltipText: {
      if (!root.running) return "netkvm aus – Klick startet"
      if (!root.connected) return "netkvm: verbinde mit " + root.state.host + " …"
      if (root.remote) return "Tastatur & Maus → Mac (Klick oder Ctrl+Alt+M: zurück)"
      return "Tastatur & Maus → PC (Klick oder Ctrl+Alt+M: zum Mac)"
    }
    onPressed: function(b) {
      if (b === Qt.RightButton)
        root.bar.run(root.running ? "systemctl --user stop netkvm" : "systemctl --user start netkvm")
      else if (root.running)
        root.bar.run("$HOME/.local/bin/netkvm toggle")
      else
        root.bar.run("systemctl --user start netkvm")
    }
  }
}
