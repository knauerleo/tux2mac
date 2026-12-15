pragma ComponentBehavior: Bound

import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Ui

// tux2mac: shows where keyboard and mouse currently go. The sender
// (systemd user unit tux2mac.service) writes $XDG_RUNTIME_DIR/tux2mac.json
// on every change and removes it on exit, so no polling is needed.
//
// Left click: switch PC ↔ Mac (or start the service if it isn't running).
// Right click: menu (send files, clipboard sync, start/stop).
// Drop files on the icon: send them to the Mac's Downloads folder.
Panel {
  id: root
  moduleName: "leo.tux2mac"
  ipcTarget: "leo.tux2mac"

  // nf-md-keyboard (U+F030C), nf-md-apple (U+F0035), nf-md-upload (U+F0552)
  readonly property string keyboardGlyph: "\u{F030C}"
  readonly property string appleGlyph: "\u{F0035}"
  readonly property string uploadGlyph: "\u{F0552}"

  readonly property string statePath: Quickshell.env("XDG_RUNTIME_DIR") + "/tux2mac.json"
  readonly property string tux2mac: Quickshell.env("HOME") + "/.local/bin/tux2mac"
  property var state: null

  readonly property bool running: state !== null
  readonly property bool connected: running && state.connected === true
  readonly property bool remote: connected && state.remote === true
  readonly property bool dataConnected: running && state.data === true
  readonly property bool clipboardSync: running && state.clipboard !== false
  readonly property var transfer: running && state.transfer ? state.transfer : null
  readonly property int transferPercent: transfer && transfer.total > 0
    ? Math.floor(100 * transfer.done / transfer.total) : 0

  readonly property string sendScript: {
    var u = String(Qt.resolvedUrl("bin/tux2mac-send"))
    if (u.indexOf("file://") === 0) u = u.slice(7)
    try { u = decodeURIComponent(u) } catch (e) {}
    return u
  }

  // The unit dies within milliseconds if it can't read /dev/input, so check
  // it shortly after starting and say why instead of silently staying dim.
  readonly property string startCommand: "systemctl --user reset-failed tux2mac; systemctl --user start tux2mac; sleep 1; "
    + "systemctl --user is-active -q tux2mac || notify-send -u critical 'tux2mac startet nicht' "
    + "\"$(journalctl --user -u tux2mac -n 20 -o cat | grep -i error | tail -n1 | tail -c 200)\""

  function sendFiles(paths) {
    Quickshell.execDetached(["bash", root.sendScript].concat(paths))
  }

  function localPath(url) {
    var u = String(url)
    if (u.indexOf("file://") !== 0) return ""
    try { return decodeURIComponent(u.slice(7)) } catch (e) { return u.slice(7) }
  }

  function statusText() {
    if (!running) return "Dienst läuft nicht"
    if (!connected) return "Verbinde mit " + state.host + " …"
    return remote ? "Tastatur & Maus → Mac" : "Tastatur & Maus → PC"
  }

  // Menu entries; rebuilt when the state changes.
  readonly property var actions: {
    var list = []
    if (running) {
      list.push({ id: "send", glyph: uploadGlyph, label: "Dateien an den Mac senden …",
                  enabled: dataConnected && transfer === null })
      // nf-md-clipboard_outline (U+F014C)
      list.push({ id: "clipboard", glyph: "\u{F014C}",
                  label: "Zwischenablage-Sync: " + (clipboardSync ? "an" : "aus"), enabled: true })
      list.push({ id: "toggle", glyph: remote ? keyboardGlyph : appleGlyph,
                  label: remote ? "Zum PC wechseln" : "Zum Mac wechseln", enabled: connected })
      // nf-md-stop (U+F04DB)
      list.push({ id: "stop", glyph: "\u{F04DB}", label: "Dienst stoppen", enabled: true })
    } else {
      // nf-md-play (U+F040A)
      list.push({ id: "start", glyph: "\u{F040A}", label: "Dienst starten", enabled: true })
    }
    return list
  }

  function activate(id) {
    if (id === "send") sendFiles([])
    else if (id === "clipboard") Quickshell.execDetached([tux2mac, "clipboard", "toggle"])
    else if (id === "toggle") Quickshell.execDetached([tux2mac, "toggle"])
    else if (id === "stop") root.bar.run("systemctl --user stop tux2mac")
    else if (id === "start") root.bar.run(startCommand)
    // The clipboard switch stays open so the new state is visible.
    if (id !== "clipboard") root.close()
  }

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
    text: root.transfer ? root.uploadGlyph : (root.remote ? root.appleGlyph : root.keyboardGlyph)
    active: root.remote || root.transfer !== null || drop.containsDrag
    opacity: root.connected || drop.containsDrag ? 1.0 : 0.4
    tooltipText: {
      if (root.opened) return ""
      if (root.transfer) return "Sende " + root.transfer.name + " … " + root.transferPercent + " %"
      if (!root.running) return "tux2mac aus – Klick startet"
      if (!root.connected) return "tux2mac: verbinde mit " + root.state.host + " …"
      return root.statusText() + " (Klick oder Ctrl+Alt+M wechselt)\nRechtsklick: Menü · Dateien hierher ziehen: an den Mac senden"
    }
    onPressed: function(b) {
      if (b === Qt.RightButton) root.toggle()
      else if (root.running) Quickshell.execDetached([root.tux2mac, "toggle"])
      else root.bar.run(root.startCommand)
    }
  }

  DropArea {
    id: drop
    anchors.fill: button
    keys: ["text/uri-list"]
    onDropped: function(ev) {
      var paths = []
      for (var i = 0; i < ev.urls.length; i++) {
        var p = root.localPath(ev.urls[i])
        if (p !== "") paths.push(p)
      }
      if (paths.length > 0) {
        root.sendFiles(paths)
        ev.acceptProposedAction()
      }
    }
  }

  KeyboardPanel {
    id: panel
    anchorItem: button
    owner: root
    bar: root.bar
    open: root.opened
    focusTarget: keyCatcher
    contentWidth: panel.fittedContentWidth(Style.space(280))
    contentHeight: panel.fittedContentHeight(layout.implicitHeight)

    PanelKeyCatcher {
      id: keyCatcher
      anchors.fill: parent
      onCloseRequested: root.close()
      onTabRequested: function(direction) { root.switchPanel(direction) }

      Column {
        id: layout
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: parent.top
        spacing: Style.space(8)

        PanelSectionHeader {
          text: "TUX2MAC"
          foreground: root.bar.foreground
          fontFamily: root.bar.fontFamily
        }

        Text {
          width: parent.width
          text: root.statusText()
          textFormat: Text.PlainText
          wrapMode: Text.WordWrap
          color: root.bar.foreground
          font.family: root.bar.fontFamily
          font.pixelSize: Style.font.body
        }

        // Transfer progress.
        Column {
          width: parent.width
          visible: root.transfer !== null
          spacing: Style.space(4)

          Text {
            width: parent.width
            text: root.transfer ? ("Sende " + root.transfer.name + " · " + root.transferPercent + " %") : ""
            textFormat: Text.PlainText
            elide: Text.ElideMiddle
            color: Qt.darker(root.bar.foreground, 1.2)
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.caption
          }

          Rectangle {
            width: parent.width
            height: Style.space(4)
            radius: height / 2
            color: Qt.rgba(root.bar.foreground.r, root.bar.foreground.g, root.bar.foreground.b, 0.15)

            Rectangle {
              width: parent.width * root.transferPercent / 100
              height: parent.height
              radius: parent.radius
              color: Color.accent
              Behavior on width { NumberAnimation { duration: 150 } }
            }
          }
        }

        Column {
          id: rows
          width: parent.width
          spacing: Style.space(2)

          Repeater {
            model: root.actions

            Rectangle {
              id: row
              required property var modelData

              width: rows.width
              implicitHeight: rowContent.implicitHeight + Style.space(14)
              radius: Style.cornerRadius
              opacity: modelData.enabled ? 1.0 : 0.4
              color: mouse.pressed && modelData.enabled
                ? Style.pressedFillFor(root.bar.foreground, Color.accent)
                : mouse.containsMouse && modelData.enabled
                  ? Style.hoverFillFor(root.bar.foreground, Color.accent)
                  : "transparent"

              Behavior on color { ColorAnimation { duration: 110 } }

              Row {
                id: rowContent
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                anchors.leftMargin: Style.space(10)
                anchors.rightMargin: Style.space(10)
                spacing: Style.space(10)

                Text {
                  anchors.verticalCenter: parent.verticalCenter
                  width: Style.space(18)
                  text: row.modelData.glyph
                  textFormat: Text.PlainText
                  color: root.bar.foreground
                  opacity: 0.7
                  font.family: root.bar.fontFamily
                  font.pixelSize: Style.font.title
                }

                Text {
                  anchors.verticalCenter: parent.verticalCenter
                  width: parent.width - Style.space(28)
                  text: row.modelData.label
                  textFormat: Text.PlainText
                  elide: Text.ElideRight
                  color: root.bar.foreground
                  font.family: root.bar.fontFamily
                  font.pixelSize: Style.font.body
                }
              }

              MouseArea {
                id: mouse
                anchors.fill: parent
                hoverEnabled: true
                enabled: row.modelData.enabled
                cursorShape: Qt.PointingHandCursor
                onClicked: root.activate(row.modelData.id)
              }
            }
          }
        }

        Text {
          width: parent.width
          visible: root.running
          text: "Dateien aufs Icon ziehen sendet sie an den Mac (Downloads)."
          textFormat: Text.PlainText
          wrapMode: Text.WordWrap
          color: Qt.darker(root.bar.foreground, 1.6)
          font.family: root.bar.fontFamily
          font.pixelSize: Style.font.caption
        }
      }
    }
  }
}
