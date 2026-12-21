import QtQuick
import Quickshell
import Quickshell.Wayland
import qs.Commons

// Full-screen click-through desktop overlay, pointer-anchored approval card,
// and bottom-center floating capsule for Omakai.
//
// Instantiated by BarWidget.qml, which owns all `omakai` CLI processes and
// passes live daemon state in via properties and action signals.
// All untrusted text from the daemon is rendered strictly as Text.PlainText.
Scope {
  id: overlayRoot

  // --- inputs from BarWidget.qml -------------------------------------------

  property var status: null
  property string phase: "idle"
  property var approvals: []
  property var secretRequests: []
  property string approvalMode: "ask"
  property bool capsuleOpen: false
  property bool voiceListening: false
  property bool voiceTranscribing: false
  property string voiceError: ""

  // Optional live conversation state from BarWidget.qml for the expandable reply card.
  property string activity: ""
  property string answer: ""
  property string output: ""
  property string askError: ""
  property bool asking: false
  property string modelName: ""

  // --- action signals (handled by BarWidget.qml) ---------------------------

  signal ask(string text)
  signal approve(string id, string decision)
  signal setMode(string mode)
  signal stop()
  signal resume()
  signal toggleVoice()
  signal doShowMe()
  signal closeCapsule()

  // --- derived state -------------------------------------------------------

  readonly property bool computerEnabled: Boolean(status && status.computer_enabled === true)
  readonly property var overlay: status && status.desktop_overlay && typeof status.desktop_overlay === "object"
    ? status.desktop_overlay
    : null
  readonly property bool overlayAllowed: computerEnabled || capsuleOpen || overlay !== null
  readonly property bool hideForCapture: Boolean(overlay && overlay.hide_for_capture === true)
  readonly property bool desktopPaused: Boolean(status && (status.desktop_paused === true || status.desktop_emergency_stopped === true))
  readonly property bool desktopEmergencyStopped: Boolean(status && status.desktop_emergency_stopped === true)

  readonly property bool hasPointerCoords: Boolean(
    overlay
    && typeof overlay.x === "number"
    && typeof overlay.y === "number"
    && isFinite(overlay.x)
    && isFinite(overlay.y)
  )
  readonly property bool hasFromCoords: Boolean(
    overlay
    && typeof overlay.from_x === "number"
    && typeof overlay.from_y === "number"
    && isFinite(overlay.from_x)
    && isFinite(overlay.from_y)
  )
  readonly property var rawMarkers: overlay && overlay.markers instanceof Array ? overlay.markers : []
  // Anti-spoofing rule: Show-Me markers are never displayed during approvals,
  // Secure Store prompts, or screenshot capture.
  readonly property bool showMarkers: !hideForCapture
    && approvals.length === 0
    && secretRequests.length === 0
    && rawMarkers.length > 0

  readonly property var desktopApprovals: {
    if (!(approvals instanceof Array)) return []
    var list = []
    for (var i = 0; i < approvals.length; i++) {
      var item = approvals[i]
      if (!item) continue
      var isChannel = typeof item.channel === "string" && item.channel !== ""
      var isComputer = typeof item.tool === "string" && item.tool.indexOf("computer__") === 0
      if (!isChannel && isComputer) list.push(item)
    }
    return list
  }
  readonly property var currentApproval: desktopApprovals.length > 0 ? desktopApprovals[0] : null
  readonly property bool hasApproval: currentApproval !== null
  readonly property bool hasPointerApproval: hasApproval && hasPointerCoords

  readonly property bool hasOverlay: Boolean(
    overlay && (
      overlay.mode === "acting"
      || overlay.mode === "approval"
      || overlay.mode === "show_me"
      || overlay.mode === "paused"
    )
  )
  readonly property bool pointerActing: Boolean(overlay && overlay.mode === "acting")
  // Gate acting strictly on actual desktop/computer activity — never light up
  // the desktop aura for unrelated background triggers, channel turns, or plain chat.
  readonly property bool isActing: pointerActing

  readonly property bool canStop: pointerActing
    || hasApproval
    || voiceListening
    || voiceTranscribing
    || asking
    || (capsuleOpen && phase === "thinking")
  readonly property bool showStatusText: voiceListening
    || voiceTranscribing
    || voiceError !== ""
    || desktopPaused
    || hasApproval
    || canStop

  readonly property string visualState: desktopPaused ? "paused"
    : pointerActing ? "acting"
    : hasApproval ? "approval"
    : showMarkers ? "showme"
    : "idle"
  readonly property bool hasGlideTrail: visualState === "acting" && hasPointerCoords && hasFromCoords

  readonly property color accentActing: "#45A9C0"
  readonly property color accentApproval: "#F59E0B"
  readonly property color accentPaused: "#EF4444"
  readonly property color accentShowMe: "#34D399"

  readonly property color stateColor: visualState === "paused" ? accentPaused
    : visualState === "approval" ? accentApproval
    : visualState === "showme" ? accentShowMe
    : accentActing

  readonly property int pointerGlideMs: 160

  property bool inputFocused: false
  property bool askedFromCapsule: false
  property bool replyDismissed: false
  property bool modeMenuOpen: false

  readonly property var approvalModes: [
    { mode: "ask", title: "Ask", detail: "You approve each change" },
    { mode: "auto", title: "Auto", detail: "Decision model approves plain steps" },
    { mode: "yolo", title: "Yolo", detail: "Changes run without asking" }
  ]

  readonly property string replyBody: {
    if (askError !== "") return askError
    if (output !== "") return output
    if (answer !== "") return answer
    return ""
  }
  readonly property bool showShowMeCard: visualState === "showme" && !hasApproval && !replyDismissed
  readonly property bool showReplyCard: !hasApproval
    && !replyDismissed
    && (((askedFromCapsule || capsuleOpen) && replyBody !== "") || showShowMeCard)
  readonly property string replyDisplayText: {
    if (replyBody !== "") return replyBody
    if (overlay && typeof overlay.label === "string" && overlay.label !== "") return String(overlay.label)
    return "Follow the numbered highlights on screen, or let Omakai do it for you."
  }

  readonly property string liveNarration: {
    if (voiceListening) return "Listening... click mic to send"
    if (voiceTranscribing) return "Transcribing..."
    if (voiceError !== "") return voiceError
    if (desktopEmergencyStopped || desktopPaused) {
      return "Desktop control paused — click Resume or run omakai resume"
    }
    if (hasApproval) {
      return formatApprovalNarration(currentApproval)
    }
    if (overlay && typeof overlay.label === "string" && overlay.label !== "") {
      return String(overlay.label)
    }
    if (activity !== "") return activity
    if (phase === "thinking" || asking) return "Working..."
    return "Ready"
  }

  readonly property var matchedScreen: {
    if (!overlay || typeof overlay.output !== "string" || overlay.output === "") return null
    if (!Quickshell.screens) return null
    var want = String(overlay.output)
    for (var i = 0; i < Quickshell.screens.length; i++) {
      var candidate = Quickshell.screens[i]
      if (candidate && String(candidate.name) === want) return candidate
    }
    return null
  }
  readonly property var activeScreen: matchedScreen !== null
    ? matchedScreen
    : (Quickshell.screens && Quickshell.screens.length > 0 ? Quickshell.screens[0] : null)
  readonly property int screenWidth: activeScreen && typeof activeScreen.width === "number" && activeScreen.width > 0
    ? Math.round(activeScreen.width)
    : 1280
  readonly property int screenHeight: activeScreen && typeof activeScreen.height === "number" && activeScreen.height > 0
    ? Math.round(activeScreen.height)
    : 800

  readonly property string pointerTipSvg: "data:image/svg+xml;utf8," + encodeURIComponent(
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">'
    + '<path d="M1.5 1.5L13 6.5L8 8.3L6.2 13.3L1.5 1.5Z" fill="#FAF6EE" stroke="#101822" stroke-width="1.4" stroke-linejoin="round"/>'
    + '</svg>'
  )

  function micGlyphSvg(col) {
    var svg = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">'
      + '<rect x="5.5" y="1.5" width="5" height="8" rx="2.5" stroke="' + col + '" stroke-width="1.5"/>'
      + '<path d="M3.2 7.5a4.8 4.8 0 0 0 9.6 0" stroke="' + col + '" stroke-width="1.5" stroke-linecap="round"/>'
      + '<path d="M8 12.3V14.5M5.8 14.5h4.4" stroke="' + col + '" stroke-width="1.5" stroke-linecap="round"/>'
      + '</svg>'
    return "data:image/svg+xml;utf8," + encodeURIComponent(svg)
  }

  function approvalAllowsAlways(item) {
    if (!item) return false
    if (item.site) return true
    if (typeof item.once_only === "boolean") return !item.once_only
    return !item.always_ask
  }

  function formatApprovalNarration(item) {
    if (!item) return "Waiting for approval"
    var raw = String(item.summary || item.tool || "").trim()
    if (raw === "") return "Waiting for approval"
    var tool = String(item.tool || "")
    if (tool.indexOf("computer__") === 0 || raw.indexOf("computer ") === 0) {
      var body = raw.indexOf("computer ") === 0 ? raw.slice("computer ".length).trim() : raw
      var firstSpace = body.indexOf(" ")
      var action = firstSpace > 0 ? body.slice(0, firstSpace) : body
      if (action === "" && tool.indexOf("computer__") === 0) {
        action = tool.slice("computer__".length)
      }
      var app = ""
      var inIdx = body.lastIndexOf(" in ")
      if (inIdx >= 0) {
        var afterIn = body.slice(inIdx + 4).trim()
        var parenIdx = afterIn.indexOf(" (")
        app = parenIdx >= 0 ? afterIn.slice(0, parenIdx).trim() : afterIn
      } else if (overlay && typeof overlay.app === "string" && overlay.app !== "") {
        var ovApp = String(overlay.app).trim()
        var ovParen = ovApp.indexOf(" (")
        app = ovParen >= 0 ? ovApp.slice(0, ovParen).trim() : ovApp
      }
      if (action !== "") {
        return app !== "" ? "Waiting approval: " + action + " in " + app : "Waiting approval: " + action
      }
    }
    return "Waiting approval: " + raw
  }

  function modeTitle(mode) {
    if (mode === "auto") return "Auto"
    if (mode === "yolo") return "Yolo"
    return "Ask"
  }

  onCapsuleOpenChanged: {
    if (capsuleOpen) {
      replyDismissed = false
    } else {
      inputFocused = false
      modeMenuOpen = false
    }
  }

  onVisualStateChanged: {
    if (visualState === "showme") replyDismissed = false
    if (visualState === "acting" || visualState === "paused") {
      modeMenuOpen = false
    }
    if (visualState === "acting") {
      capsuleInput.focus = false
      inputFocused = false
    }
  }

  component PlainText: Text {
    textFormat: Text.PlainText
    font.family: Style.font.family
    color: "#eef3f8"
  }

  // --- Layer 1: Click-Through Full-Screen Visual Layer ---------------------

  PanelWindow {
    id: visualLayer

    visible: !overlayRoot.hideForCapture
      && overlayRoot.overlayAllowed
      && (overlayRoot.visualState === "acting"
        || overlayRoot.visualState === "approval"
        || overlayRoot.visualState === "showme"
        || overlayRoot.visualState === "paused")

    anchors {
      top: true
      bottom: true
      left: true
      right: true
    }

    color: "transparent"
    exclusionMode: ExclusionMode.Ignore
    WlrLayershell.namespace: "omakai-desktop-overlay"
    WlrLayershell.layer: WlrLayer.Overlay
    WlrLayershell.keyboardFocus: WlrKeyboardFocus.None

    // Empty mask makes the entire full-screen surface 100% click-through.
    mask: Region {}

    Binding {
      target: visualLayer
      property: "screen"
      value: overlayRoot.matchedScreen
      when: overlayRoot.matchedScreen !== null
    }

    // Subtle 2px screen-edge perimeter aura (3px crimson when paused/emergency stopped).
    Rectangle {
      id: screenAura
      anchors.fill: parent
      color: "transparent"
      visible: overlayRoot.visualState === "acting"
        || overlayRoot.visualState === "approval"
        || overlayRoot.visualState === "paused"
      border.width: overlayRoot.visualState === "paused" ? 3 : 2
      border.color: Qt.rgba(
        overlayRoot.stateColor.r,
        overlayRoot.stateColor.g,
        overlayRoot.stateColor.b,
        overlayRoot.visualState === "paused" ? 0.78 : 0.55
      )

      Behavior on border.color {
        ColorAnimation { duration: 180 }
      }
    }

    // Subtle curved teal Bezier glide trail during acting moves when (from_x, from_y) is present.
    Canvas {
      id: glideTrail
      anchors.fill: parent
      visible: overlayRoot.hasGlideTrail

      readonly property real startX: overlayRoot.hasGlideTrail
        ? Math.max(0, Math.min(width, (overlayRoot.overlay.from_x / 1000.0) * width))
        : 0
      readonly property real startY: overlayRoot.hasGlideTrail
        ? Math.max(0, Math.min(height, (overlayRoot.overlay.from_y / 1000.0) * height))
        : 0
      readonly property real endX: overlayRoot.hasGlideTrail
        ? Math.max(0, Math.min(width, (overlayRoot.overlay.x / 1000.0) * width))
        : 0
      readonly property real endY: overlayRoot.hasGlideTrail
        ? Math.max(0, Math.min(height, (overlayRoot.overlay.y / 1000.0) * height))
        : 0

      onVisibleChanged: if (visible) requestPaint()
      onStartXChanged: if (visible) requestPaint()
      onStartYChanged: if (visible) requestPaint()
      onEndXChanged: if (visible) requestPaint()
      onEndYChanged: if (visible) requestPaint()
      onWidthChanged: if (visible) requestPaint()
      onHeightChanged: if (visible) requestPaint()

      onPaint: {
        var ctx = getContext("2d")
        ctx.clearRect(0, 0, width, height)
        if (!overlayRoot.hasGlideTrail) return
        var dx = endX - startX
        var dy = endY - startY
        var dist = Math.sqrt(dx * dx + dy * dy)
        if (dist < 6) return

        var arc = Math.min(72, dist * 0.22)
        var nx = -dy / dist
        var ny = dx / dist
        var cx = (startX + endX) / 2 + nx * arc
        var cy = (startY + endY) / 2 + ny * arc

        var grad = ctx.createLinearGradient(startX, startY, endX, endY)
        grad.addColorStop(0.0, "rgba(69, 169, 192, 0.04)")
        grad.addColorStop(0.55, "rgba(69, 169, 192, 0.34)")
        grad.addColorStop(1.0, "rgba(69, 169, 192, 0.72)")

        ctx.save()
        ctx.beginPath()
        ctx.moveTo(startX, startY)
        ctx.quadraticCurveTo(cx, cy, endX, endY)
        ctx.strokeStyle = grad
        ctx.lineWidth = 2.5
        ctx.lineCap = "round"
        ctx.stroke()

        ctx.beginPath()
        ctx.arc(startX, startY, 3, 0, Math.PI * 2)
        ctx.fillStyle = "rgba(69, 169, 192, 0.28)"
        ctx.fill()
        ctx.restore()
      }
    }

    // Constrained "Show Me" branded markers (strictly hidden during approvals,
    // vault secret prompts, and screenshot capture).
    Repeater {
      model: overlayRoot.showMarkers ? overlayRoot.rawMarkers : []

      Item {
        id: markerItem
        required property var modelData
        required property int index

        readonly property real normX: modelData && typeof modelData.x === "number" && isFinite(modelData.x) ? modelData.x : 0
        readonly property real normY: modelData && typeof modelData.y === "number" && isFinite(modelData.y) ? modelData.y : 0
        readonly property real normW: modelData && typeof modelData.width === "number" && isFinite(modelData.width) ? modelData.width : 0
        readonly property real normH: modelData && typeof modelData.height === "number" && isFinite(modelData.height) ? modelData.height : 0
        readonly property bool isBox: normW > 0 && normH > 0
        readonly property string badgeText: modelData && modelData.index !== undefined && modelData.index !== null
          ? String(modelData.index)
          : String(index + 1)

        width: isBox ? Math.max(28, (normW / 1000.0) * visualLayer.width + 8) : 44
        height: isBox ? Math.max(28, (normH / 1000.0) * visualLayer.height + 8) : 44
        x: Math.round(Math.max(0, Math.min(visualLayer.width - width, (normX / 1000.0) * visualLayer.width - width / 2)))
        y: Math.round(Math.max(0, Math.min(visualLayer.height - height, (normY / 1000.0) * visualLayer.height - height / 2)))

        Rectangle {
          anchors.fill: parent
          radius: markerItem.isBox ? 9 : width / 2
          color: Qt.rgba(52 / 255, 211 / 255, 153 / 255, 0.12)
          border.width: 2.5
          border.color: overlayRoot.accentShowMe
        }

        Rectangle {
          x: Math.round(Math.max(2, Math.min(visualLayer.width - 24, markerItem.x - 10)) - markerItem.x)
          y: Math.round(Math.max(2, Math.min(visualLayer.height - 24, markerItem.y - 10)) - markerItem.y)
          width: 22
          height: 22
          radius: 11
          color: "#10B981"
          border.width: 2
          border.color: "#0b1017"

          PlainText {
            anchors.centerIn: parent
            text: markerItem.badgeText
            color: "#052017"
            font.family: "monospace"
            font.pixelSize: 11
            font.bold: true
          }
        }
      }
    }

    // Omakai pointer + Pulsing Target Ring at normalized (0..1000) coordinates.
    Item {
      id: pointerGroup
      visible: overlayRoot.hasPointerCoords
        && (overlayRoot.pointerActing || overlayRoot.hasPointerApproval || overlayRoot.desktopPaused)
      width: 1
      height: 1
      x: overlayRoot.hasPointerCoords
        ? Math.max(0, Math.min(visualLayer.width, (overlayRoot.overlay.x / 1000.0) * visualLayer.width))
        : 0
      y: overlayRoot.hasPointerCoords
        ? Math.max(0, Math.min(visualLayer.height, (overlayRoot.overlay.y / 1000.0) * visualLayer.height))
        : 0

      Behavior on x {
        enabled: visualLayer.visible && pointerGroup.visible
        NumberAnimation {
          duration: overlayRoot.pointerGlideMs
          easing.type: Easing.OutCubic
        }
      }
      Behavior on y {
        enabled: visualLayer.visible && pointerGroup.visible
        NumberAnimation {
          duration: overlayRoot.pointerGlideMs
          easing.type: Easing.OutCubic
        }
      }

      // Sleek 26px pulsing target ring centered on the pointer hotspot (transparent fill so labels stay readable).
      Rectangle {
        id: targetRing
        x: -13
        y: -13
        width: 26
        height: 26
        radius: 13
        color: "transparent"
        border.width: 2
        border.color: overlayRoot.stateColor

        SequentialAnimation {
          running: visualLayer.visible && pointerGroup.visible && !overlayRoot.desktopPaused
          loops: Animation.Infinite
          alwaysRunToEnd: true

          ParallelAnimation {
            NumberAnimation {
              target: targetRing
              property: "scale"
              from: 0.92
              to: 1.24
              duration: 750
              easing.type: Easing.OutQuad
            }
            NumberAnimation {
              target: targetRing
              property: "opacity"
              from: 0.95
              to: 0.38
              duration: 750
              easing.type: Easing.OutQuad
            }
          }
          ParallelAnimation {
            NumberAnimation {
              target: targetRing
              property: "scale"
              from: 1.24
              to: 0.92
              duration: 750
              easing.type: Easing.InOutQuad
            }
            NumberAnimation {
              target: targetRing
              property: "opacity"
              from: 0.38
              to: 0.95
              duration: 750
              easing.type: Easing.InOutQuad
            }
          }
        }
      }

      // Crisp pointer arrow tip at the hotspot.
      Image {
        x: -2
        y: -2
        width: 16
        height: 16
        source: overlayRoot.pointerTipSvg
        sourceSize.width: 32
        sourceSize.height: 32
        smooth: true
      }

      // Omakai circular medallion, offset so the target button label underneath is never obscured.
      Rectangle {
        x: 16
        y: 16
        width: 34
        height: 34
        radius: 17
        color: "#101822"
        border.width: 2
        border.color: overlayRoot.stateColor
        opacity: overlayRoot.desktopPaused ? 0.72 : 1.0

        Image {
          anchors.centerIn: parent
          width: 22
          height: 22
          source: Qt.resolvedUrl("logo.svg")
          sourceSize.width: 64
          sourceSize.height: 64
          smooth: true
        }
      }
    }
  }

  // --- Layer 2a: Content-Sized Pointer-Anchored Approval Window ------------

  PanelWindow {
    id: approvalWindow

    visible: !overlayRoot.hideForCapture
      && overlayRoot.overlayAllowed
      && overlayRoot.hasApproval
      && overlayRoot.visualState !== "acting"
      && !overlayRoot.pointerActing

    readonly property int cardMargin: 14
    readonly property int dockReserve: capsuleWindow.implicitHeight + 34
    readonly property int cardWidth: Math.min(310, Math.max(240, overlayRoot.screenWidth - 28))
    readonly property int cardHeight: Math.max(120, Math.ceil(approvalCol.implicitHeight + 24))

    anchors {
      top: true
      left: true
    }
    margins {
      left: {
        if (!overlayRoot.hasPointerCoords) {
          return Math.round((overlayRoot.screenWidth - cardWidth) / 2)
        }
        var tx = (overlayRoot.overlay.x / 1000.0) * overlayRoot.screenWidth
        var leftX = tx - cardWidth - 26
        if (leftX >= cardMargin) return Math.round(leftX)
        var rightX = tx + 52
        if (rightX + cardWidth <= overlayRoot.screenWidth - cardMargin) return Math.round(rightX)
        return Math.round(Math.max(cardMargin, Math.min(overlayRoot.screenWidth - cardWidth - cardMargin, tx - cardWidth / 2)))
      }
      top: {
        if (!overlayRoot.hasPointerCoords) {
          return Math.round(Math.max(cardMargin, overlayRoot.screenHeight - dockReserve - cardHeight))
        }
        var ty = (overlayRoot.overlay.y / 1000.0) * overlayRoot.screenHeight
        var maxY = Math.max(cardMargin, overlayRoot.screenHeight - dockReserve - cardHeight)
        var belowY = ty + 24
        if (belowY <= maxY) return Math.round(Math.max(cardMargin, belowY))
        var aboveY = ty - cardHeight - 24
        return Math.round(Math.max(cardMargin, Math.min(maxY, aboveY)))
      }
    }

    implicitWidth: cardWidth
    implicitHeight: cardHeight
    color: "transparent"
    exclusionMode: ExclusionMode.Ignore
    WlrLayershell.namespace: "omakai-desktop-approval"
    WlrLayershell.layer: WlrLayer.Overlay
    WlrLayershell.keyboardFocus: visible && !overlayRoot.inputFocused && !overlayRoot.modeMenuOpen
      ? WlrKeyboardFocus.OnDemand
      : WlrKeyboardFocus.None

    Binding {
      target: approvalWindow
      property: "screen"
      value: overlayRoot.matchedScreen
      when: overlayRoot.matchedScreen !== null
    }

    Rectangle {
      id: approvalCard
      anchors.fill: parent
      focus: approvalWindow.visible && !capsuleInput.activeFocus && !overlayRoot.modeMenuOpen

      readonly property bool allowsAlways: overlayRoot.approvalAllowsAlways(overlayRoot.currentApproval)

      radius: 13
      color: "#0f151e"
      border.width: 1
      border.color: Qt.rgba(245 / 255, 158 / 255, 11 / 255, 0.62)

      Keys.onPressed: function(event) {
        if (!overlayRoot.hasApproval) return
        var id = String(overlayRoot.currentApproval.id || "")
        if (id === "") return
        if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter || event.key === Qt.Key_Y) {
          overlayRoot.approve(id, "allow")
          event.accepted = true
        } else if (event.key === Qt.Key_A && approvalCard.allowsAlways) {
          overlayRoot.approve(id, "always")
          event.accepted = true
        } else if (event.key === Qt.Key_Escape || event.key === Qt.Key_N) {
          overlayRoot.approve(id, "deny")
          event.accepted = true
        }
      }

      MouseArea {
        anchors.fill: parent
        z: -1
        onPressed: approvalCard.forceActiveFocus()
      }

      Column {
        id: approvalCol
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: parent.top
        anchors.margins: 12
        spacing: 8

        Item {
          width: parent.width
          height: 20

          Row {
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            spacing: 6

            Rectangle {
              width: badgeLabel.implicitWidth + 14
              height: 18
              radius: 9
              color: Qt.rgba(245 / 255, 158 / 255, 11 / 255, 0.16)

              PlainText {
                id: badgeLabel
                anchors.centerIn: parent
                text: "APPROVAL"
                color: "#FBBF24"
                font.family: "monospace"
                font.pixelSize: 10
                font.bold: true
              }
            }

            PlainText {
              visible: overlayRoot.desktopApprovals.length > 1
              anchors.verticalCenter: parent.verticalCenter
              text: "1/" + String(overlayRoot.desktopApprovals.length)
              color: "#8b949e"
              font.family: "monospace"
              font.pixelSize: 10
            }
          }

          PlainText {
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            width: Math.min(implicitWidth, parent.width * 0.48)
            horizontalAlignment: Text.AlignRight
            text: overlayRoot.currentApproval ? String(overlayRoot.currentApproval.tool || "") : ""
            color: "#8b949e"
            font.family: "monospace"
            font.pixelSize: 11
            elide: Text.ElideRight
          }
        }

        PlainText {
          width: parent.width
          text: overlayRoot.currentApproval
            ? String(overlayRoot.currentApproval.summary || overlayRoot.currentApproval.tool || "")
            : ""
          color: "#eef3f8"
          font.pixelSize: 13
          font.bold: true
          wrapMode: Text.Wrap
          maximumLineCount: 4
          elide: Text.ElideRight
        }

        PlainText {
          width: parent.width
          visible: text !== ""
          text: overlayRoot.currentApproval ? String(overlayRoot.currentApproval.reason || "") : ""
          color: "#9ba7b4"
          font.pixelSize: 12
          wrapMode: Text.Wrap
          maximumLineCount: 2
          elide: Text.ElideRight
        }

        Row {
          width: parent.width
          spacing: 7

          readonly property int buttonCount: approvalCard.allowsAlways ? 3 : 2
          readonly property real buttonWidth: Math.floor((width - spacing * (buttonCount - 1)) / buttonCount)

          // Allow
          Rectangle {
            width: parent.buttonWidth
            height: 32
            radius: 8
            color: allowMouse.containsMouse ? "#3490a8" : "#2D8197"

            PlainText {
              anchors.centerIn: parent
              text: "Allow"
              color: "#FAF6EE"
              font.pixelSize: 12
              font.bold: true
            }

            MouseArea {
              id: allowMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: if (overlayRoot.currentApproval) overlayRoot.approve(String(overlayRoot.currentApproval.id || ""), "allow")
            }
          }

          // Always (only when permitted by policy)
          Rectangle {
            visible: approvalCard.allowsAlways
            width: parent.buttonWidth
            height: 32
            radius: 8
            color: alwaysMouse.containsMouse
              ? Qt.rgba(69 / 255, 169 / 255, 192 / 255, 0.28)
              : Qt.rgba(69 / 255, 169 / 255, 192 / 255, 0.18)
            border.width: 1
            border.color: Qt.rgba(69 / 255, 169 / 255, 192 / 255, 0.45)

            PlainText {
              anchors.centerIn: parent
              text: "Always"
              color: "#a7e4f2"
              font.pixelSize: 12
              font.bold: true
            }

            MouseArea {
              id: alwaysMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: if (overlayRoot.currentApproval) overlayRoot.approve(String(overlayRoot.currentApproval.id || ""), "always")
            }
          }

          // Deny
          Rectangle {
            width: parent.buttonWidth
            height: 32
            radius: 8
            color: denyMouse.containsMouse
              ? Qt.rgba(239 / 255, 68 / 255, 68 / 255, 0.24)
              : Qt.rgba(239 / 255, 68 / 255, 68 / 255, 0.14)
            border.width: 1
            border.color: Qt.rgba(239 / 255, 68 / 255, 68 / 255, 0.42)

            PlainText {
              anchors.centerIn: parent
              text: "Deny"
              color: "#fca5a5"
              font.pixelSize: 12
              font.bold: true
            }

            MouseArea {
              id: denyMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: if (overlayRoot.currentApproval) overlayRoot.approve(String(overlayRoot.currentApproval.id || ""), "deny")
            }
          }
        }

        PlainText {
          width: parent.width
          text: approvalCard.allowsAlways
            ? "Y / Return: Allow · A: Always · N / Esc: Deny"
            : "Y / Return: Allow · N / Esc: Deny"
          color: "#6e7a8a"
          font.family: "monospace"
          font.pixelSize: 10
          elide: Text.ElideRight
        }
      }
    }
  }

  // --- Layer 2b: Content-Sized Bottom-Center Floating Capsule Window -------

  PanelWindow {
    id: capsuleWindow

    visible: !overlayRoot.hideForCapture
      && overlayRoot.overlayAllowed
      && (overlayRoot.capsuleOpen
        || overlayRoot.voiceListening
        || overlayRoot.voiceTranscribing
        || overlayRoot.voiceError !== ""
        || overlayRoot.desktopPaused
        || overlayRoot.hasOverlay
        || overlayRoot.hasApproval)

    anchors {
      bottom: true
    }
    margins {
      bottom: 20
    }

    implicitWidth: Math.min(580, Math.max(320, overlayRoot.screenWidth - 28))
    implicitHeight: Math.max(48, Math.ceil(dockContainer.implicitHeight))
    color: "transparent"
    exclusionMode: ExclusionMode.Ignore
    WlrLayershell.namespace: "omakai-desktop-capsule"
    WlrLayershell.layer: WlrLayer.Overlay
    // Never take keyboard focus while acting; enable OnDemand only when idle/waiting
    // and the user opened the capsule or Show-Me card.
    WlrLayershell.keyboardFocus: (overlayRoot.visualState === "acting" || overlayRoot.pointerActing)
      ? WlrKeyboardFocus.None
      : ((overlayRoot.capsuleOpen
          || overlayRoot.inputFocused
          || overlayRoot.showShowMeCard)
        ? WlrKeyboardFocus.OnDemand
        : WlrKeyboardFocus.None)

    // While acting, expose ONLY the Mic (voice barge-in) and Stop buttons so virtual
    // clicks can never hit the mode pill or text input, while barge-in stays clickable.
    mask: Region {
      item: (overlayRoot.visualState === "acting" || overlayRoot.pointerActing)
        ? actingControls
        : dockContainer
    }

    Binding {
      target: capsuleWindow
      property: "screen"
      value: overlayRoot.matchedScreen
      when: overlayRoot.matchedScreen !== null
    }

    Column {
      id: dockContainer
      anchors.bottom: parent.bottom
      anchors.horizontalCenter: parent.horizontalCenter
      width: capsuleWindow.implicitWidth
      spacing: 10

      // Compact expandable reply card above the capsule.
      Rectangle {
        id: replyCard
        visible: overlayRoot.showReplyCard
        focus: overlayRoot.showShowMeCard && !capsuleInput.activeFocus && !overlayRoot.modeMenuOpen
        Keys.onEscapePressed: overlayRoot.replyDismissed = true
        width: parent.width
        height: replyCol.implicitHeight + 24
        radius: 14
        color: "#0d131b"
        border.width: 1
        border.color: overlayRoot.askError !== ""
          ? Qt.rgba(239 / 255, 68 / 255, 68 / 255, 0.45)
          : overlayRoot.visualState === "showme"
            ? Qt.rgba(52 / 255, 211 / 255, 153 / 255, 0.48)
            : Qt.rgba(1, 1, 1, 0.14)

        Column {
          id: replyCol
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.top: parent.top
          anchors.margins: 12
          spacing: 8

          Item {
            width: parent.width
            height: 18

            PlainText {
              anchors.left: parent.left
              anchors.verticalCenter: parent.verticalCenter
              text: overlayRoot.askError !== "" ? "OMAKAI · ERROR"
                : overlayRoot.visualState === "showme" ? "OMAKAI · SHOW ME"
                : "OMAKAI · REPLY"
              color: overlayRoot.askError !== "" ? "#fca5a5"
                : overlayRoot.visualState === "showme" ? "#34D399"
                : "#45A9C0"
              font.family: "monospace"
              font.pixelSize: 11
              font.bold: true
            }

            Row {
              anchors.right: parent.right
              anchors.verticalCenter: parent.verticalCenter
              spacing: 8

              PlainText {
                visible: overlayRoot.visualState === "showme" || overlayRoot.modelName !== ""
                anchors.verticalCenter: parent.verticalCenter
                text: overlayRoot.visualState === "showme"
                  ? "Guidance only · Esc to dismiss"
                  : overlayRoot.modelName
                color: "#8b949e"
                font.family: "monospace"
                font.pixelSize: 11
              }

              Rectangle {
                width: 20
                height: 20
                radius: 10
                color: replyCloseMouse.containsMouse ? Qt.rgba(1, 1, 1, 0.12) : "transparent"

                PlainText {
                  anchors.centerIn: parent
                  text: "x"
                  color: "#9ba7b4"
                  font.family: "monospace"
                  font.pixelSize: 11
                }

                MouseArea {
                  id: replyCloseMouse
                  anchors.fill: parent
                  hoverEnabled: true
                  cursorShape: Qt.PointingHandCursor
                  onClicked: overlayRoot.replyDismissed = true
                }
              }
            }
          }

          Flickable {
            id: replyFlick
            width: parent.width
            height: Math.min(replyText.implicitHeight, 180)
            contentWidth: width
            contentHeight: replyText.implicitHeight
            clip: true
            boundsBehavior: Flickable.StopAtBounds
            onContentHeightChanged: if (overlayRoot.asking) contentY = Math.max(0, contentHeight - height)

            PlainText {
              id: replyText
              width: replyFlick.width
              text: overlayRoot.replyDisplayText
              color: overlayRoot.askError !== "" ? "#fca5a5" : "#dce4ee"
              font.pixelSize: 13
              wrapMode: Text.Wrap
            }
          }

          // Show-Me guidance footer CTA: hand the highlighted steps over to Omakai.
          Item {
            visible: overlayRoot.visualState === "showme" && !overlayRoot.asking && !overlayRoot.desktopPaused
            width: parent.width
            height: 36

            Rectangle {
              anchors.top: parent.top
              anchors.left: parent.left
              anchors.right: parent.right
              height: 1
              color: Qt.rgba(1, 1, 1, 0.08)
            }

            Rectangle {
              anchors.right: parent.right
              anchors.bottom: parent.bottom
              width: doShowMeLabel.implicitWidth + 24
              height: 30
              radius: 8
              color: doShowMeMouse.containsMouse ? "#159f72" : "#10B981"

              PlainText {
                id: doShowMeLabel
                anchors.centerIn: parent
                text: "Do it for me"
                color: "#052017"
                font.pixelSize: 12
                font.bold: true
              }

              MouseArea {
                id: doShowMeMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: {
                  overlayRoot.askedFromCapsule = true
                  overlayRoot.replyDismissed = false
                  overlayRoot.doShowMe()
                }
              }
            }
          }
        }
      }

      // Compact 48px dark-glass floating capsule pill.
      Rectangle {
        id: capsuleBar
        width: parent.width
        height: 48
        radius: height / 2
        color: "#0e141d"
        border.width: 1
        border.color: overlayRoot.voiceListening
          ? Qt.rgba(16 / 255, 185 / 255, 129 / 255, 0.72)
          : overlayRoot.voiceError !== ""
            ? Qt.rgba(239 / 255, 68 / 255, 68 / 255, 0.56)
            : overlayRoot.visualState === "paused"
              ? Qt.rgba(239 / 255, 68 / 255, 68 / 255, 0.58)
              : overlayRoot.visualState === "approval"
                ? Qt.rgba(245 / 255, 158 / 255, 11 / 255, 0.58)
                : overlayRoot.visualState === "acting"
                  ? Qt.rgba(69 / 255, 169 / 255, 192 / 255, 0.58)
                  : overlayRoot.visualState === "showme"
                    ? Qt.rgba(52 / 255, 211 / 255, 153 / 255, 0.50)
                    : Qt.rgba(1, 1, 1, 0.16)

        // Left: Omakai logo icon with colored status beacon dot.
        Rectangle {
          id: capsuleLogo
          anchors.left: parent.left
          anchors.leftMargin: 8
          anchors.verticalCenter: parent.verticalCenter
          width: 32
          height: 32
          radius: 16
          color: overlayRoot.voiceListening
            ? Qt.rgba(16 / 255, 185 / 255, 129 / 255, 0.24)
            : Qt.rgba(35 / 255, 104 / 255, 122 / 255, 0.24)
          border.width: 1
          border.color: overlayRoot.voiceListening
            ? Qt.rgba(16 / 255, 185 / 255, 129 / 255, 0.65)
            : Qt.rgba(69 / 255, 169 / 255, 192 / 255, 0.42)

          Image {
            anchors.centerIn: parent
            width: 22
            height: 22
            source: Qt.resolvedUrl("logo.svg")
            sourceSize.width: 64
            sourceSize.height: 64
            smooth: true
          }

          Rectangle {
            id: capsuleBeacon
            anchors.right: parent.right
            anchors.bottom: parent.bottom
            anchors.rightMargin: -1
            anchors.bottomMargin: -1
            width: 9
            height: 9
            radius: 4.5
            color: overlayRoot.voiceListening ? "#10B981" : overlayRoot.stateColor
            border.width: 2
            border.color: "#0e141d"

            SequentialAnimation {
              running: overlayRoot.voiceListening
              loops: Animation.Infinite
              alwaysRunToEnd: true

              ParallelAnimation {
                NumberAnimation { target: capsuleBeacon; property: "scale"; from: 1.0; to: 1.38; duration: 550; easing.type: Easing.OutQuad }
                NumberAnimation { target: capsuleBeacon; property: "opacity"; from: 1.0; to: 0.45; duration: 550; easing.type: Easing.OutQuad }
              }
              ParallelAnimation {
                NumberAnimation { target: capsuleBeacon; property: "scale"; from: 1.38; to: 1.0; duration: 550; easing.type: Easing.InOutQuad }
                NumberAnimation { target: capsuleBeacon; property: "opacity"; from: 0.45; to: 1.0; duration: 550; easing.type: Easing.InOutQuad }
              }
            }
          }
        }

        // Right controls: Mode pill, Stop / Resume button, and idle dismiss button.
        Row {
          id: capsuleControls
          anchors.right: parent.right
          anchors.rightMargin: 8
          anchors.verticalCenter: parent.verticalCenter
          spacing: 6

          // Mode pill (Ask / Auto / Yolo) opens a 3-option popover; hidden during acting and paused.
          Rectangle {
            id: modePill
            visible: overlayRoot.visualState !== "acting" && overlayRoot.visualState !== "paused"
            enabled: visible
            anchors.verticalCenter: parent.verticalCenter
            width: modeLabel.implicitWidth + 18
            height: 30
            radius: 15
            color: (modeMouse.containsMouse || overlayRoot.modeMenuOpen)
              ? Qt.rgba(1, 1, 1, 0.11)
              : Qt.rgba(1, 1, 1, 0.06)
            border.width: 1
            border.color: overlayRoot.modeMenuOpen
              ? Qt.rgba(69 / 255, 169 / 255, 192 / 255, 0.65)
              : overlayRoot.approvalMode === "auto"
                ? Qt.rgba(69 / 255, 169 / 255, 192 / 255, 0.48)
                : overlayRoot.approvalMode === "yolo"
                  ? Qt.rgba(245 / 255, 158 / 255, 11 / 255, 0.50)
                  : Qt.rgba(1, 1, 1, 0.14)

            PlainText {
              id: modeLabel
              anchors.centerIn: parent
              text: overlayRoot.modeTitle(overlayRoot.approvalMode)
              color: overlayRoot.approvalMode === "auto" ? "#7dd3e8"
                : overlayRoot.approvalMode === "yolo" ? "#FBBF24"
                : "#c9d3df"
              font.family: "monospace"
              font.pixelSize: 11
              font.bold: true
            }

            MouseArea {
              id: modeMouse
              anchors.fill: parent
              enabled: modePill.visible
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: overlayRoot.modeMenuOpen = !overlayRoot.modeMenuOpen
            }
          }

          // Grouped Mic + Stop controls so both stay inside the Wayland input mask
          // while acting (enabling voice barge-in and emergency stop).
          Row {
            id: actingControls
            anchors.verticalCenter: parent.verticalCenter
            spacing: 6

            // Push-to-talk microphone button (between mode pill and Stop/Resume).
            Rectangle {
              id: micButton
              anchors.verticalCenter: parent.verticalCenter
              width: 32
              height: 32
              radius: 16
              color: overlayRoot.voiceListening
                ? "#10B981"
                : overlayRoot.voiceTranscribing
                  ? Qt.rgba(16 / 255, 185 / 255, 129 / 255, 0.22)
                  : micMouse.containsMouse
                    ? Qt.rgba(1, 1, 1, 0.13)
                    : Qt.rgba(1, 1, 1, 0.06)
              border.width: 1
              border.color: overlayRoot.voiceListening
                ? "#6ee7b7"
                : overlayRoot.voiceTranscribing
                  ? Qt.rgba(52 / 255, 211 / 255, 153 / 255, 0.55)
                  : Qt.rgba(1, 1, 1, 0.16)

              // Soft emerald halo ring while listening.
              Rectangle {
                id: micHalo
                visible: overlayRoot.voiceListening
                anchors.centerIn: parent
                width: 38
                height: 38
                radius: 19
                color: "transparent"
                border.width: 2
                border.color: Qt.rgba(16 / 255, 185 / 255, 129 / 255, 0.55)

                SequentialAnimation {
                  running: overlayRoot.voiceListening
                  loops: Animation.Infinite
                  alwaysRunToEnd: true

                  ParallelAnimation {
                    NumberAnimation { target: micHalo; property: "scale"; from: 0.94; to: 1.18; duration: 600; easing.type: Easing.OutQuad }
                    NumberAnimation { target: micHalo; property: "opacity"; from: 0.85; to: 0.18; duration: 600; easing.type: Easing.OutQuad }
                  }
                  ParallelAnimation {
                    NumberAnimation { target: micHalo; property: "scale"; from: 1.18; to: 0.94; duration: 600; easing.type: Easing.InOutQuad }
                    NumberAnimation { target: micHalo; property: "opacity"; from: 0.18; to: 0.85; duration: 600; easing.type: Easing.InOutQuad }
                  }
                }
              }

              Image {
                anchors.centerIn: parent
                width: 16
                height: 16
                source: overlayRoot.micGlyphSvg(
                  overlayRoot.voiceListening ? "#052017"
                    : overlayRoot.voiceTranscribing ? "#6ee7b7"
                    : "#c9d3df"
                )
                sourceSize.width: 32
                sourceSize.height: 32
                smooth: true
              }

              MouseArea {
                id: micMouse
                anchors.fill: parent
                enabled: true
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: overlayRoot.toggleVoice()
              }
            }

            // Crimson Stop button when thinking, waiting for approval, acting, or recording voice.
            Rectangle {
              id: stopButton
              visible: overlayRoot.canStop
              anchors.verticalCenter: parent.verticalCenter
              width: stopLabel.implicitWidth + 22
              height: 32
              radius: 16
              color: stopMouse.containsMouse
                ? Qt.rgba(239 / 255, 68 / 255, 68 / 255, 0.28)
                : Qt.rgba(239 / 255, 68 / 255, 68 / 255, 0.16)
              border.width: 1
              border.color: Qt.rgba(239 / 255, 68 / 255, 68 / 255, 0.50)

              PlainText {
                id: stopLabel
                anchors.centerIn: parent
                text: "Stop"
                color: "#fca5a5"
                font.family: "monospace"
                font.pixelSize: 12
                font.bold: true
              }

              MouseArea {
                id: stopMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: overlayRoot.stop()
              }
            }
          }

          // Green Resume button when desktop control is paused or emergency stopped.
          Rectangle {
            visible: overlayRoot.desktopPaused || overlayRoot.desktopEmergencyStopped
            anchors.verticalCenter: parent.verticalCenter
            width: resumeLabel.implicitWidth + 24
            height: 32
            radius: 16
            color: resumeMouse.containsMouse
              ? Qt.rgba(16 / 255, 185 / 255, 129 / 255, 0.30)
              : Qt.rgba(16 / 255, 185 / 255, 129 / 255, 0.20)
            border.width: 1
            border.color: Qt.rgba(52 / 255, 211 / 255, 153 / 255, 0.52)

            PlainText {
              id: resumeLabel
              anchors.centerIn: parent
              text: "Resume"
              color: "#6ee7b7"
              font.family: "monospace"
              font.pixelSize: 12
              font.bold: true
            }

            MouseArea {
              id: resumeMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: overlayRoot.resume()
            }
          }

          // Compact dismiss button when idle so the user can tuck the capsule away.
          Rectangle {
            visible: !overlayRoot.canStop
              && !overlayRoot.desktopPaused
              && !overlayRoot.hasApproval
              && !overlayRoot.voiceListening
              && !overlayRoot.voiceTranscribing
              && overlayRoot.capsuleOpen
            anchors.verticalCenter: parent.verticalCenter
            width: 28
            height: 28
            radius: 14
            color: closeMouse.containsMouse ? Qt.rgba(1, 1, 1, 0.12) : Qt.rgba(1, 1, 1, 0.05)
            border.width: 1
            border.color: Qt.rgba(1, 1, 1, 0.12)

            PlainText {
              anchors.centerIn: parent
              text: "x"
              color: "#9ba7b4"
              font.family: "monospace"
              font.pixelSize: 12
            }

            MouseArea {
              id: closeMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: {
                capsuleInput.focus = false
                overlayRoot.inputFocused = false
                overlayRoot.closeCapsule()
              }
            }
          }
        }

        // Center: live narration when acting/waiting/paused, or inline TextInput when idle.
        Item {
          id: capsuleCenter
          anchors.left: capsuleLogo.right
          anchors.leftMargin: 10
          anchors.right: capsuleControls.left
          anchors.rightMargin: 10
          anchors.top: parent.top
          anchors.bottom: parent.bottom
          clip: true

          PlainText {
            visible: overlayRoot.showStatusText
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            text: overlayRoot.liveNarration
            color: overlayRoot.voiceListening ? "#6ee7b7"
              : (overlayRoot.voiceError !== "" || overlayRoot.desktopPaused) ? "#fca5a5"
              : overlayRoot.hasApproval ? "#fde68a"
              : "#dce4ee"
            font.pixelSize: 13
            elide: Text.ElideRight
          }

          Item {
            visible: !overlayRoot.showStatusText
            anchors.fill: parent

            PlainText {
              visible: capsuleInput.text === ""
              anchors.left: parent.left
              anchors.right: parent.right
              anchors.verticalCenter: parent.verticalCenter
              text: "Ask or steer Omakai..."
              color: "#7b8898"
              font.pixelSize: 13
              elide: Text.ElideRight
            }

            TextInput {
              id: capsuleInput
              enabled: overlayRoot.visualState !== "acting"
              anchors.left: parent.left
              anchors.right: parent.right
              anchors.verticalCenter: parent.verticalCenter
              color: "#eef3f8"
              selectionColor: Qt.rgba(69 / 255, 169 / 255, 192 / 255, 0.45)
              selectedTextColor: "#FAF6EE"
              font.family: Style.font.family
              font.pixelSize: 13
              clip: true
              selectByMouse: true

              onActiveFocusChanged: overlayRoot.inputFocused = activeFocus

              onAccepted: {
                var words = String(text || "").trim()
                if (words === "") return
                overlayRoot.askedFromCapsule = true
                overlayRoot.replyDismissed = false
                overlayRoot.ask(words)
                text = ""
              }

              Keys.onEscapePressed: {
                if (overlayRoot.modeMenuOpen) {
                  overlayRoot.modeMenuOpen = false
                  return
                }
                if (overlayRoot.visualState === "showme" && !overlayRoot.replyDismissed) {
                  overlayRoot.replyDismissed = true
                  return
                }
                focus = false
                overlayRoot.inputFocused = false
                if (!overlayRoot.canStop && !overlayRoot.desktopPaused && !overlayRoot.hasApproval) {
                  overlayRoot.closeCapsule()
                }
              }
            }

            MouseArea {
              anchors.fill: parent
              enabled: overlayRoot.visualState !== "acting"
              cursorShape: Qt.IBeamCursor
              propagateComposedEvents: true
              onPressed: function(mouse) {
                overlayRoot.modeMenuOpen = false
                overlayRoot.inputFocused = true
                capsuleInput.forceActiveFocus()
                mouse.accepted = false
              }
            }
          }
        }
      }
    }
  }

  // --- Layer 2c: Content-Sized 3-Option Approval Mode Popover Window -------

  PanelWindow {
    id: modePopoverWindow

    visible: !overlayRoot.hideForCapture
      && overlayRoot.overlayAllowed
      && overlayRoot.modeMenuOpen
      && modePill.visible
      && overlayRoot.visualState !== "acting"
      && !overlayRoot.pointerActing
      && overlayRoot.visualState !== "paused"

    readonly property int menuWidth: 264
    readonly property int menuHeight: Math.max(120, Math.ceil(modePopoverCol.implicitHeight + 18))
    readonly property int capsuleLeft: Math.round((overlayRoot.screenWidth - capsuleWindow.implicitWidth) / 2)

    anchors {
      top: true
      left: true
    }
    margins {
      left: Math.round(Math.max(
        14,
        Math.min(
          overlayRoot.screenWidth - menuWidth - 14,
          capsuleLeft + capsuleControls.x + modePill.x + modePill.width / 2 - menuWidth / 2
        )
      ))
      top: Math.round(Math.max(14, overlayRoot.screenHeight - 20 - capsuleBar.height - menuHeight - 8))
    }

    implicitWidth: menuWidth
    implicitHeight: menuHeight
    color: "transparent"
    exclusionMode: ExclusionMode.Ignore
    WlrLayershell.namespace: "omakai-desktop-mode-menu"
    WlrLayershell.layer: WlrLayer.Overlay
    WlrLayershell.keyboardFocus: WlrKeyboardFocus.OnDemand

    Binding {
      target: modePopoverWindow
      property: "screen"
      value: overlayRoot.matchedScreen
      when: overlayRoot.matchedScreen !== null
    }

    Rectangle {
      id: modePopover
      anchors.fill: parent
      focus: modePopoverWindow.visible
      Keys.onEscapePressed: overlayRoot.modeMenuOpen = false

      radius: 12
      color: "#0f151e"
      border.width: 1
      border.color: Qt.rgba(1, 1, 1, 0.16)

      Column {
        id: modePopoverCol
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: parent.top
        anchors.margins: 9
        spacing: 6

        Item {
          width: parent.width
          height: 18

          PlainText {
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            text: "APPROVAL MODE"
            color: "#8b949e"
            font.family: "monospace"
            font.pixelSize: 10
            font.bold: true
          }

          Rectangle {
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            width: 18
            height: 18
            radius: 9
            color: modeCloseMouse.containsMouse ? Qt.rgba(1, 1, 1, 0.12) : "transparent"

            PlainText {
              anchors.centerIn: parent
              text: "x"
              color: "#9ba7b4"
              font.family: "monospace"
              font.pixelSize: 11
            }

            MouseArea {
              id: modeCloseMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: overlayRoot.modeMenuOpen = false
            }
          }
        }

        Repeater {
          model: overlayRoot.approvalModes

          Rectangle {
            id: modeRow
            required property var modelData
            readonly property bool isSelected: overlayRoot.approvalMode === modelData.mode
            readonly property bool isYolo: modelData.mode === "yolo"

            width: modePopoverCol.width
            height: modeRowCol.implicitHeight + 12
            radius: 8
            color: isYolo
              ? (modeRowMouse.containsMouse
                  ? Qt.rgba(245 / 255, 158 / 255, 11 / 255, 0.22)
                  : Qt.rgba(245 / 255, 158 / 255, 11 / 255, isSelected ? 0.16 : 0.08))
              : (modeRowMouse.containsMouse
                  ? Qt.rgba(1, 1, 1, 0.10)
                  : (isSelected ? Qt.rgba(69 / 255, 169 / 255, 192 / 255, 0.14) : "transparent"))
            border.width: 1
            border.color: isYolo
              ? Qt.rgba(245 / 255, 158 / 255, 11 / 255, isSelected ? 0.65 : 0.38)
              : (isSelected ? Qt.rgba(69 / 255, 169 / 255, 192 / 255, 0.48) : Qt.rgba(1, 1, 1, 0.08))

            Column {
              id: modeRowCol
              anchors.left: parent.left
              anchors.right: modeCheck.left
              anchors.verticalCenter: parent.verticalCenter
              anchors.leftMargin: 9
              anchors.rightMargin: 8
              spacing: 2

              Row {
                spacing: 6

                PlainText {
                  text: modeRow.modelData.title
                  color: modeRow.isYolo ? "#FBBF24" : "#eef3f8"
                  font.pixelSize: 12
                  font.bold: true
                }

                Rectangle {
                  visible: modeRow.isYolo
                  anchors.verticalCenter: parent.verticalCenter
                  width: yoloWarnLabel.implicitWidth + 10
                  height: 16
                  radius: 8
                  color: Qt.rgba(245 / 255, 158 / 255, 11 / 255, 0.18)

                  PlainText {
                    id: yoloWarnLabel
                    anchors.centerIn: parent
                    text: "NO PROMPTS"
                    color: "#FBBF24"
                    font.family: "monospace"
                    font.pixelSize: 9
                    font.bold: true
                  }
                }
              }

              PlainText {
                width: parent.width
                text: modeRow.modelData.detail
                color: modeRow.isYolo ? "#fde68a" : "#9ba7b4"
                font.pixelSize: 11
                elide: Text.ElideRight
              }
            }

            PlainText {
              id: modeCheck
              anchors.right: parent.right
              anchors.rightMargin: 9
              anchors.verticalCenter: parent.verticalCenter
              text: modeRow.isSelected ? "✓" : ""
              color: modeRow.isYolo ? "#FBBF24" : "#45A9C0"
              font.family: "monospace"
              font.pixelSize: 12
              font.bold: true
            }

            MouseArea {
              id: modeRowMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: {
                overlayRoot.modeMenuOpen = false
                if (!modeRow.isSelected) {
                  overlayRoot.setMode(modeRow.modelData.mode)
                }
              }
            }
          }
        }
      }
    }
  }
}
