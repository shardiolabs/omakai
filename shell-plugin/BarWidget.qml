import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui

// Omakai in the Omarchy bar. This widget holds no logic: every fact it shows
// comes from the `omakai` CLI in JSON mode, and every action is one `omakai`
// command.
//
//   state     omakai watch --json          one Status object per line; it exits
//                                          when the daemon goes, so it is restarted
//   ask       omakai ask --json [--session <id>] [--space <name>] -- <text>
//                                          one Event object per line, then a
//                                          final "turn" or "error" line; --space
//                                          when a Space is picked in Settings
//   approve   omakai approve <id> [--always | --deny]
//   mode      omakai mode ask|auto|bypass  how changes are approved; the current one
//                                          is `approval_mode` in the state
//   models    omakai model list --json     one RecipeInfo object per line, from
//                                          every provider (keystone, omarchy, endpoint);
//                                          `needs_setup` says what a model waits for
//   switch    omakai model use <name>      the listed name, whichever provider runs it
//   stop      omakai stop                  immediately halt desktop automation and cancel turns
//                                          (also stops any active `omakai ask` process)
//   resume    omakai resume                clear desktop pause or emergency stop
//   chat      omarchy-launch-or-focus-tui --app-id=org.omakai.chat omakai
//   /command  omakai <command> <words>     a line typed with a leading slash; its
//                                          output is shown as plain text
//                                          (/keep, /connect, /skills, /triggers and
//                                          /connectors are shorter names: omakai model
//                                          keep, model connect, skill, trigger list and
//                                          mcp; /schedule is /triggers, or omakai
//                                          trigger <words>)
//                                          (/spaces and /artifacts are omakai space
//                                          list and artifact list; /space <name> and
//                                          /space off pick the Space that ask uses)
//   triggers  omakai trigger list --json   one object per line
//   spaces    omakai space list --json     one SpaceInfo object per line
//   artifacts omakai artifact list <space> --json
//                                          one ArtifactInfo object per line, for the
//                                          Space picked in Settings
//   open      omakai artifact open <space> <name>
//                                          shows an artifact in the preview panel
//   secret    omakai vault respond <id> [--cancel | --name <n> --kind <k> ...]
//                                          answers a Secure Store request; the secret
//                                          goes to the command's stdin, never its argv
//   voice     omakai voice --json          record a short local voice clip and print
//                                          one `{"transcript":"..."}` JSON line
//
// Everything the CLI prints is untrusted text: it is only ever bound to
// Text.PlainText, and it reaches a command line only as an argv entry.
BarWidget {
  id: root
  moduleName: "omakai.assistant"
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  // --- what the CLI told us -------------------------------------------------

  // "starting" until the first status line, then "ok"; "stopped" when
  // `omakai watch` exits (daemon not running), "missing" when there is no
  // `omakai` command at all.
  property string link: "starting"
  property var status: null

  // One word for the whole widget: starting, missing, stopped, idle, thinking,
  // waiting_approval, model_down, asleep or loading. Not named `state`: every Item has one.
  readonly property string phase: link !== "ok" ? link
    : (status && typeof status.state === "string" ? status.state : "idle")
  readonly property var approvals: status && status.pending_approvals instanceof Array ? status.pending_approvals : []
  readonly property var secretRequests: status && status.pending_secrets instanceof Array ? status.pending_secrets : []
  readonly property bool desktopPaused: Boolean(status && status.desktop_paused === true)
  readonly property bool desktopEmergencyStopped: Boolean(status && status.desktop_emergency_stopped === true)
  readonly property bool desktopHalted: desktopPaused || desktopEmergencyStopped
  readonly property var desktopOverlay: status && status.desktop_overlay && typeof status.desktop_overlay === "object"
    ? status.desktop_overlay
    : null
  readonly property bool desktopActing: Boolean(desktopOverlay && desktopOverlay.mode === "acting")
  property bool capsuleOpen: false
  property bool voiceListening: false
  property bool voiceStopping: false
  property bool voiceCancelled: false
  property string voiceError: ""
  property bool voiceDone: false
  property int voiceExitCode: 0
  property bool voiceOutDone: false
  property bool voiceErrDone: false
  property string pendingSecretInput: ""
  property string secretError: ""
  // The model that is asleep to free its memory; it loads when the popup opens.
  readonly property string asleepName: status && typeof status.asleep === "string" ? status.asleep : ""
  readonly property string approvalMode: status && typeof status.approval_mode === "string"
    ? status.approval_mode
    : "ask"
  // The three ways to be asked, strictest first. Each row sets its own mode, so going
  // back to asking never passes through bypass.
  readonly property var approvalModes: [
    { mode: "ask", title: "Ask", detail: "You approve each change" },
    { mode: "auto", title: "Auto", detail: "A decision model approves plain steps; the rest ask you" },
    { mode: "bypass", title: "Bypass", detail: "Skip ordinary prompts" }
  ]
  readonly property bool alwaysOn: status && status.keep === "always_on"
  readonly property string modelName: status && status.model && status.model.recipe ? String(status.model.recipe) : ""
  property var lastArtifact: null

  // The session the popup is talking in, so a second question follows the
  // first. A popup opened again starts a new one.
  property string session: ""
  property string question: ""
  property string answer: ""
  property string activity: ""
  property string askError: ""
  // What a slash command printed; shown instead of an answer.
  property string output: ""
  property var triggers: []
  property var spaces: []
  property var spaceArtifacts: []
  property string activeSpace: ""
  // Models that cannot run on this machine are listed only on request.
  property bool showUnfit: false
  readonly property var fitModels: models.filter(function(m) { return !m.unfit_reason || m.active === true })
  readonly property int unfitCount: models.length - fitModels.length
  property bool answered: false
  readonly property bool asking: askProc.running
  readonly property int answerLimit: 20000

  property var models: []
  property string modelError: ""
  property string switchingTo: ""

  // --- popup ----------------------------------------------------------------

  property bool popupOpen: false
  property string view: "ask"   // "ask" | "menu"
  readonly property bool opened: popupOpen

  function open() { showView("ask") }
  function close() { popupOpen = false }

  function showView(name) {
    view = name
    popupOpen = true
    if (link !== "ok" && !watchProc.running) startWatch()
    if (name === "menu") { refreshModels(); refreshTriggers(); refreshSpaces() }
  }

  onPopupOpenChanged: {
    if (popupOpen && view === "ask") { focusInput.restart(); prime() }
    // A popup opened again starts a new conversation, so nothing of the old one may stay
    // on screen: an old answer above a new session would look like a follow-up.
    if (!popupOpen && !asking) {
      resetConversation()
      input.text = ""
    }
  }
  onViewChanged: if (popupOpen && view === "ask") focusInput.restart()
  // The field is disabled while a turn runs, which drops its focus.
  onAskingChanged: if (!asking && popupOpen && view === "ask") focusInput.restart()

  // `omarchy-shell omakai toggle` (or ask / close / capsule) opens the ask box or capsule from a keybinding.
  IpcHandler {
    target: "omakai"
    function toggle(): void { if (root.popupOpen) root.close(); else root.open() }
    function ask(): void { root.open() }
    function close(): void { root.close() }
    function settings(): void { root.showView("menu") }
    function capsule(): void { root.toggleCapsule() }
  }

  // The popup has to be mapped before an item inside it can take the keyboard.
  Timer {
    id: focusInput
    interval: 60
    onTriggered: if (root.popupOpen && root.view === "ask" && input.visible) input.forceActiveFocus()
  }

  // --- presentation ---------------------------------------------------------

  readonly property color textColor: Commons.Color.popups.text
  readonly property color dimColor: Qt.darker(textColor, 1.5)

  // Nerd Font (md-) glyphs for non-resting states (thinking, approval, asleep, errors).
  // When resting (idle, loading, starting), the bar renders Omakai's monochrome origami samurai
  // silhouette tinted to the active shell foreground colour so it follows every theme.
  readonly property bool useBrandIcon: phase === "idle" || phase === "loading" || phase === "starting"

  readonly property string glyph: phase === "thinking" ? "\u{F01D8}"
    : phase === "waiting_approval" ? "\u{F0ECC}"
    : phase === "model_down" ? "\u{F16A7}"
    : phase === "asleep" ? "\u{F04B2}"
    : phase === "stopped" ? "\u{F06A6}"
    : phase === "missing" ? "\u{F169F}"
    : ""

  function brandBarSvg(col) {
    var hex = String(col || "#ffffff")
    var opacityAttr = ""
    if (hex.length === 9 && hex.charAt(0) === "#") {
      var alpha = parseInt(hex.slice(1, 3), 16) / 255
      hex = "#" + hex.slice(3)
      if (!isNaN(alpha) && alpha < 1) {
        opacityAttr = ' fill-opacity="' + (Math.round(alpha * 10000) / 10000) + '"'
      }
    }
    var svg = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">'
      + '<path fill="' + hex + '"' + opacityAttr + ' fill-rule="evenodd" d="'
      + 'M 2 1 L 12 8 L 22 1 L 20 8 L 23 11 L 21 12 L 23 16 L 18 18 L 20 21 L 12 23 '
      + 'L 4 21 L 6 18 L 1 16 L 3 12 L 1 11 L 4 8 Z '
      + 'M 5 11 L 12 10 L 19 11 L 17 15.5 L 12 18 L 7 15.5 Z '
      + 'M 7 18 L 12 20 L 17 18 L 12 22 Z '
      + 'M 8 3.5 L 12 2 L 16 3.5 L 12 6 Z '
      + 'M 7.5 12 H 10.5 V 15 H 7.5 Z M 13.5 12 H 16.5 V 15 H 13.5 Z"/>'
      + '</svg>'
    return "data:image/svg+xml;utf8," + encodeURIComponent(svg)
  }

  readonly property string phaseText: desktopEmergencyStopped ? "Desktop control paused (emergency stop)"
    : desktopPaused ? "Desktop control paused"
    : phase === "thinking" ? "Thinking…"
    : phase === "waiting_approval" ? "Needs your approval"
    : phase === "model_down" ? "No model running"
    : phase === "asleep" ? (asleepName !== "" ? asleepName + " is asleep, wakes when you ask" : "Asleep, wakes when you ask")
    : phase === "loading" ? "Loading the model…"
    : phase === "stopped" ? "Not running"
    : phase === "missing" ? "Not installed"
    : phase === "starting" ? "Connecting…"
    : (modelName !== "" ? modelName : "Ready")

  // The dot beside the status: calm when ready, loud only when something is wanted of you.
  readonly property color phaseColor: phase === "waiting_approval" || desktopHalted ? Commons.Color.urgent
    : phase === "thinking" || phase === "loading" ? Commons.Color.warning
    : phase === "idle" ? Commons.Color.accent
    : dimColor
  readonly property string modelLine: status && status.model
    ? String(status.model.recipe) + " · " + Math.round(status.model.context_tokens / 1024) + "k context · " + String(status.model.location)
    : phase === "loading" ? (asleepName !== "" ? asleepName + " · " : "") + "loading…"
    : asleepName !== "" ? asleepName + " · asleep, wakes when you type"
    : link === "ok" ? "model stopped · loads when you ask" : ""

  // The bar's tooltip is an Omarchy-owned text sink whose format this plugin
  // cannot set, so nothing markup-shaped goes into it.
  function plain(value) {
    return String(value === undefined || value === null ? "" : value).replace(/</g, "‹").replace(/&/g, "+")
  }

  // --- the omakai CLI -------------------------------------------------------

  // The arguments stay argv: nothing typed or received is ever spliced into
  // the script. Exit 127 means there is no omakai command.
  readonly property string cliScript: 'PATH="$PATH:$HOME/.local/bin"; command -v omakai >/dev/null 2>&1 || exit 127; exec omakai "$@"'

  function cli(args) {
    return ["sh", "-c", cliScript, "omakai"].concat(args)
  }

  // A question is coming: the model reads ahead while it is typed.
  function prime() {
    if (asking) return
    run(session !== "" ? ["prime", "--session", session] : ["prime"])
  }

  function run(args) {
    Quickshell.execDetached(cli(args))
  }

  function parse(line) {
    var text = String(line || "").trim()
    if (text === "" || text.charAt(0) !== "{") return null
    try {
      var value = JSON.parse(text)
      return value !== null && typeof value === "object" ? value : null
    } catch (e) {
      return null
    }
  }

  function startWatch() {
    retry.stop()
    if (!watchProc.running) watchProc.running = true
  }

  function readStatus(line) {
    var value = parse(line)
    if (!value) return
    if (typeof value.state !== "string") return
    status = value
    link = "ok"
  }

  function ask(text) {
    var words = String(text || "").trim()
    if (words === "" || askProc.running || cmdProc.running || link !== "ok") return false
    stoppedByUser = false
    question = words
    answer = ""
    output = ""
    activity = ""
    askError = ""
    answered = false
    lastArtifact = null
    var args = ["ask", "--json"]
    if (session !== "") args.push("--session", session)
    if (activeSpace !== "") args.push("--space", activeSpace)
    askProc.command = cli(args.concat(["--", words]))
    askProc.running = true
    return true
  }

  function resetConversation() {
    session = ""
    lastArtifact = null
    question = ""
    answer = ""
    output = ""
    askError = ""
    activity = ""
    answered = false
  }

  // What Enter does: a line that starts with "/" is a command, anything else a question.
  function submit(text) {
    var words = String(text || "").trim()
    if (words === "") return false
    if (asking || cmdProc.running) {
      // Keep what was typed; it can be sent when this one is done.
      activity = "Still working on the last one. Stop it, or wait."
      return false
    }
    if (words.charAt(0) === "/") {
      var name = words.slice(1).split(/\s+/)[0]
      // "/etc/hosts, what is this?" is a question, not a command.
      if (name.indexOf("/") < 0 && name.indexOf(".") < 0) return slash(words.slice(1).trim())
    }
    return ask(words)
  }

  // The same commands the chat has: "/bypass on" runs `omakai bypass on` and shows what it
  // printed. A few belong to this popup. Each word stays its own argument.
  readonly property var commandHelp: [
    "/chat                 open the full chat",
    "/model                choose a model (or /model use <name>)",
    "/connect <url>        connect to an OpenAI-compatible endpoint",
    "/new                  start a new conversation (also: /clear)",
    "/status               what is running",
    "/mode ask|auto|bypass choose approval mode (ask, auto decision model, or bypass)",
    "/bypass on|off        stop or resume asking for approval",
    "/keep always|smart    keep the model loaded, or let it sleep",
    "/skills               list skills (also: show, enable, disable, install, remove, new, reload)",
    "/triggers             what runs on a schedule (also: /schedule)",
    "/trigger run <name>   run a trigger now (also: log, show, enable, disable, remove)",
    "/mcp                  MCP servers (also: /connectors, /mcp catalog, /mcp add --preset <id>)",
    "/channel list         chats that reach Omakai, such as WhatsApp",
    "/spaces               your Spaces (also: /space new, show, instructions, remove)",
    "/space <name>         ask in that Space from now on; /space off stops",
    "/artifacts            artifacts in your Spaces (also: /artifact show, history, diff, open, remove)",
    "/vault list           list stored credentials",
    "/site list            list allowed sites",
    "/sudo status          show root access settings",
    "/audit [session]      review recent tool decisions",
    "/doctor               check the setup"
  ]
  readonly property var spaceWords: ["list", "new", "show", "instructions", "remove"]
  readonly property var cliCommands: ["status", "mode", "bypass", "vault", "site", "sudo", "audit", "skill", "trigger", "mcp", "channel", "space", "artifact", "doctor", "cancel", "stop", "resume", "model", "sessions", "daemon"]

  function slash(line) {
    var words = String(line || "").split(/\s+/).filter(function(w) { return w !== "" })
    var name = words.length > 0 ? words[0] : "help"
    var args = words.slice(1)
    if (name === "chat") { openChat(); return true }
    if ((name === "model" || name === "models") && args.length === 0) { showView("menu"); return true }
    if (name === "new" || name === "clear") { resetConversation(); return true }
    if (name === "help") { showOutput("/help", commandHelp.join("\n")); return true }
    // A word after /space that is not one of the command's own is the Space to ask in.
    if ((name === "space" || name === "spaces") && args.length > 0 && spaceWords.indexOf(args[0]) < 0) {
      var off = args[0] === "off"
      activeSpace = off ? "" : args[0]
      refreshArtifacts(activeSpace)
      showOutput("/" + line, off ? "No active Space." : "Active Space: " + args[0] + ".")
      return true
    }
    var argv = name === "keep" ? ["model", "keep"].concat(args)
      : name === "connect" ? ["model", "connect"].concat(args)
      : name === "skills" ? (args.length === 0 ? ["skill", "list"] : ["skill"].concat(args))
      : name === "triggers" ? ["trigger", "list"]
      : (name === "schedule" || name === "schedules") ? (args.length === 0 ? ["trigger", "list"] : ["trigger"].concat(args))
      : name === "connectors" ? ["mcp"].concat(args)
      : name === "spaces" ? ["space"].concat(args)
      : name === "artifacts" ? ["artifact", "list"]
      : cliCommands.indexOf(name) >= 0 ? [name].concat(args)
      : null
    if (argv === null) { showOutput("/" + line, "Unknown command /" + name + ". Type /help for the list."); return false }
    if (cmdProc.running || link !== "ok") return false
    showOutput("/" + line, "")
    cmdProc.command = cli(argv)
    cmdProc.running = true
    cmdLimit.interval = (argv[0] === "trigger" && argv[1] === "run") ? 3600000 : 120000
    cmdLimit.restart()
    return true
  }

  // Show what a command printed where an answer would be.
  function showOutput(asked, text) {
    question = asked
    answer = ""
    askError = ""
    activity = ""
    answered = false
    lastArtifact = null
    output = String(text || "")
  }

  function refreshTriggers() {
    if (link !== "ok" || triggersProc.running) return
    triggersProc.running = true
  }

  function refreshSpaces() {
    if (link !== "ok" || spacesProc.running) return
    spacesProc.running = true
  }

  function refreshArtifacts(spaceName) {
    if (!spaceName || spaceName === "") {
      spaceArtifacts = []
      return
    }
    if (link !== "ok" || artifactsProc.running) return
    artifactsProc.command = cli(["artifact", "list", String(spaceName), "--json"])
    artifactsProc.running = true
  }

  function selectSpace(name) {
    var next = String(name || "")
    activeSpace = (activeSpace === next) ? "" : next
    refreshArtifacts(activeSpace)
  }

  function openArtifact(art) {
    if (!art || !art.space || !art.name) return
    // `omakai artifact open` launches the chromeless web-app panel via omakaid's built-in loopback server.
    run(["artifact", "open", String(art.space), String(art.name)])
  }

  function readSpaces(text) {
    var lines = String(text || "").split("\n")
    var list = []
    for (var i = 0; i < lines.length && list.length < 20; i++) {
      var one = parse(lines[i])
      if (one && typeof one.name === "string" && one.name !== "") list.push(one)
    }
    spaces = list
    if (activeSpace !== "") refreshArtifacts(activeSpace)
  }

  function readArtifacts(text) {
    var lines = String(text || "").split("\n")
    var list = []
    for (var i = 0; i < lines.length && list.length < 20; i++) {
      var one = parse(lines[i])
      if (one && typeof one.name === "string" && one.name !== "") list.push(one)
    }
    spaceArtifacts = list
  }

  function readTriggers(text) {
    var lines = String(text || "").split("\n")
    var list = []
    for (var i = 0; i < lines.length && list.length < 20; i++) {
      var one = parse(lines[i])
      if (one && typeof one.name === "string" && one.name !== "") list.push(one)
    }
    triggers = list
  }

  function triggerDetail(trigger) {
    // `schedule` says when it runs in words ("daily at 07:00", "watch budget.csv"); an older
    // CLI only sends `every`.
    var parts = [String(trigger.schedule || ("every " + String(trigger.every || "?")))]
    if (trigger.enabled === false) parts.push("paused")
    if (trigger.runs > 0) parts.push((trigger.last_ok ? "ok: " : "") + String(trigger.last_summary || ""))
    else parts.push("not run yet")
    return parts.join(" · ")
  }

  property bool stoppedByUser: false

  function stopAsking() {
    if (!askProc.running) return
    stoppedByUser = true
    askProc.running = false
  }

  // Models answer in Markdown, and Markdown can embed HTML and images, which would be
  // fetched from wherever the text says. Neither is ever wanted here: show them as text.
  function markdownSafe(text) {
    return String(text || "").replace(/</g, "&lt;").replace(/!\[/g, "[")
  }

  function stopVoice() {
    voiceCancelled = true
    voiceListening = false
    voiceStopping = false
    if (voiceProc.running) voiceProc.running = false
  }

  // Also stops turns started elsewhere, such as in the chat.
  function stopEverything() {
    stopVoice()
    stopAsking()
    run(["cancel"])
  }

  function emergencyStop() {
    stopVoice()
    stopAsking()
    run(["stop"])
  }

  function hasComputerControlActive() {
    if (desktopHalted || desktopOverlayItem.hasOverlay) return true
    for (var i = 0; i < approvals.length; i++) {
      var item = approvals[i]
      var isChannel = item && typeof item.channel === "string" && item.channel !== ""
      if (item && !isChannel && String(item.tool || "").indexOf("computer__") === 0) return true
    }
    return false
  }

  // Normal Stop cancels the local ask/voice turn when computer control is not active;
  // Emergency Stop (`omakai stop`) runs when computer control is active.
  function stopFromCapsule() {
    var wasAsking = asking
    stopVoice()
    if (hasComputerControlActive()) {
      emergencyStop()
      return
    }
    if (wasAsking) {
      stopAsking()
    } else if (phase === "thinking" || phase === "waiting_approval") {
      run(["cancel"])
    }
  }

  function resumeDesktop() {
    run(["resume"])
  }

  function setApprovalMode(mode) {
    var next = String(mode || "")
    if (next === "ask" || next === "auto" || next === "bypass") run(["mode", next])
  }

  function toggleCapsule() {
    capsuleOpen = !capsuleOpen
    if (capsuleOpen && link !== "ok" && !watchProc.running) startWatch()
  }

  // Strip every leading "/" so room audio can never trigger a slash command like /mode bypass or /resume.
  function sanitizeVoiceTranscript(raw) {
    var text = String(raw || "").trim()
    while (text.length > 0 && text.charAt(0) === "/") {
      text = text.slice(1).trim()
    }
    return text
  }

  // Send a plain prompt directly to `omakai ask --json` (never slash-command parsing)
  // and open the capsule reply card cleanly.
  function runAsk(text) {
    var words = String(text || "").trim()
    if (words === "" || link !== "ok" || cmdProc.running) return false
    if (askProc.running) stopAsking()
    capsuleOpen = true
    desktopOverlayItem.askedFromCapsule = true
    desktopOverlayItem.replyDismissed = false
    return ask(words)
  }

  function toggleVoice() {
    if (link !== "ok") return
    if (voiceListening && voiceProc.running) {
      voiceListening = false
      voiceStopping = true
      if (typeof voiceProc.signal === "function") voiceProc.signal(15)
      else voiceProc.running = false
      return
    }
    if (voiceProc.running) return
    voiceErrorTimer.stop()
    voiceError = ""
    voiceStopping = false
    voiceDone = false
    voiceOutDone = false
    voiceErrDone = false
    // Barge-in immediately if Omakai is currently thinking or acting on screen.
    if (phase === "thinking" || asking || desktopActing) {
      stopEverything()
    }
    voiceCancelled = false
    capsuleOpen = true
    voiceListening = true
    voiceProc.command = cli(["voice", "--json"])
    voiceProc.running = true
  }

  function finishVoice() {
    if (!voiceDone || !voiceOutDone || !voiceErrDone) return
    voiceDone = false
    voiceListening = false
    voiceStopping = false
    if (voiceCancelled) {
      voiceCancelled = false
      return
    }
    var rawOut = String(voiceOut.text || "").trim()
    var rawErr = String(voiceErr.text || "").trim()
    if (voiceExitCode === 0) {
      var parsed = null
      var lines = rawOut.split("\n")
      for (var i = lines.length - 1; i >= 0; i--) {
        var candidate = parse(lines[i])
        if (candidate && typeof candidate.transcript === "string") {
          parsed = candidate
          break
        }
      }
      var clean = parsed ? sanitizeVoiceTranscript(parsed.transcript) : ""
      if (clean !== "") {
        voiceError = ""
        runAsk(clean)
        return
      }
      voiceError = "No speech detected."
      voiceErrorTimer.restart()
      return
    }
    voiceError = (rawErr !== "" ? rawErr : "Voice input failed.").slice(0, 240)
    voiceErrorTimer.restart()
  }

  function appendAnswer(text) {
    if (answer.length >= answerLimit) return
    var next = answer + String(text || "")
    answer = next.length > answerLimit ? next.slice(0, answerLimit) + "…" : next
  }

  function readEvent(line) {
    var value = parse(line)
    if (!value) return

    switch (value.type) {
    case "session":
      if (typeof value.session === "string") session = value.session
      break
    case "text_delta":
      appendAnswer(value.text)
      break
    case "tool_started":
      activity = String(value.summary || value.tool || "")
      break
    case "tool_finished":
      activity = ""
      break
    case "approval_requested":
      activity = "Waiting for your approval"
      break
    case "approval_resolved":
      activity = ""
      break
    case "secret_requested":
      activity = "Waiting for secret in secure store"
      break
    case "secret_resolved":
      activity = ""
      break
    case "progress":
      activity = String(value.message || value.stage || "")
      break
    case "artifact_updated":
      if (value.artifact && value.artifact.name) {
        lastArtifact = value.artifact
        activity = "Saved artifact " + String(value.artifact.name) + "." + String(value.artifact.format || "md") + " (v" + String(value.artifact.version || 1) + ")"
        refreshSpaces()
      }
      break
    case "turn":
      // The last line of a turn. Its text only matters when nothing streamed.
      if (typeof value.session === "string") session = value.session
      if (answer === "" && typeof value.text === "string") appendAnswer(value.text)
      if (value.stopped === "step_limit") activity = "Stopped at the step limit. Continue in the chat."
      break
    case "error":
      askError = String(value.message || "Omakai could not answer.").slice(0, 600)
      break
    }
  }

  function approve(id, decision) {
    if (decision === "deny") run(["approve", String(id), "--deny"])
    else if (decision === "always") run(["approve", String(id), "--always"])
    else run(["approve", String(id)])
  }

  function approvalAllowsAlways(item) {
    if (!item) return false
    if (item.site) return true
    return !item.always_ask && !item.once_only
  }

  function respondSecret(req, secret, username, save) {
    if (secretProc.running) return
    secretError = ""
    var args = ["vault", "respond", String(req.id || ""), "--name", String(req.name || ""), "--kind", String(req.kind || "token")]
    if (req.origin) { args.push("--origin"); args.push(String(req.origin)) }
    if (username && String(username).trim() !== "") { args.push("--username"); args.push(String(username).trim()) }
    if (req.env_var) { args.push("--env"); args.push(String(req.env_var)) }
    if (req.prompt) { args.push("--prompt"); args.push(String(req.prompt)) }
    if (!save) args.push("--once")
    pendingSecretInput = String(secret || "")
    secretProc.stdinEnabled = true
    secretProc.command = cli(args)
    secretProc.running = true
  }

  function cancelSecret(id) {
    pendingSecretInput = ""
    secretError = ""
    run(["vault", "respond", String(id), "--cancel"])
  }

  function refreshModels() {
    modelError = ""
    if (link !== "ok" || modelsProc.running) return
    modelsProc.running = true
  }

  // One RecipeInfo per line; no recipes, no output.
  function readModels(text) {
    var lines = String(text || "").split("\n")
    var list = []
    for (var i = 0; i < lines.length && list.length < 30; i++) {
      var one = parse(lines[i])
      if (one && typeof one.name === "string" && one.name !== "") list.push(one)
    }
    models = list
  }

  // Who runs a model: Keystone, Omarchy's local models, or an endpoint. Empty
  // for a daemon older than providers.
  function providerLabel(model) {
    var id = String(model.provider || "")
    return id === "keystone" ? "Keystone" : id === "omarchy" ? "Omarchy" : id === "endpoint" ? "Endpoint" : id
  }

  function modelDetail(model) {
    var parts = []
    var provider = providerLabel(model)
    if (provider !== "") parts.push(provider)
    if (model.unfit_reason) {
      parts.push(String(model.unfit_reason))
      return parts.join(" · ")
    }
    // Fits this machine, but the program that runs it is missing or down.
    if (model.needs_setup) parts.push(String(model.needs_setup))
    if (model.context_tokens) parts.push(Math.round(model.context_tokens / 1024) + "k context")
    if (model.tokens_per_second) parts.push(Math.round(model.tokens_per_second) + " tok/s")
    if (model.downloaded === false) parts.push("not downloaded")
    return parts.join(" · ")
  }

  function useModel(name) {
    if (useProc.running || String(name || "") === "") return
    modelError = ""
    // The daemon would refuse with these same words; say them here, where they show.
    for (var i = 0; i < models.length; i++) {
      if (models[i].name === name && models[i].needs_setup) {
        modelError = String(name) + " " + String(models[i].needs_setup) + ". Run: omakai model setup"
        return
      }
    }
    switchingTo = String(name)
    useProc.command = cli(["model", "use", String(name)])
    useProc.running = true
  }

  // The login shell gives the terminal the session's PATH, as the shell's own
  // launchers do. `-c` continues the last session, the one the popup just used.
  function openChat() {
    var argv = ["omarchy-launch-or-focus-tui", "--app-id=org.omakai.chat", "omakai"]
    if (answered && session !== "") argv.push("--resume", session)
    Quickshell.execDetached(["bash", "-lc", 'exec "$@"', "bash"].concat(argv))
    close()
  }

  Component.onCompleted: startWatch()
  Component.onDestruction: {
    retry.stop()
    voiceErrorTimer.stop()
    watchProc.running = false
    askProc.running = false
    voiceProc.running = false
  }

  Process {
    id: watchProc
    command: root.cli(["watch", "--json"])
    stdout: SplitParser { onRead: function(line) { root.readStatus(line) } }
    onExited: function(exitCode) {
      root.status = null
      root.link = exitCode === 127 ? "missing" : "stopped"
      retry.restart()
    }
  }

  // The daemon may start later (or omakai be installed later), so keep asking,
  // slowly when there is nothing to ask.
  Timer {
    id: retry
    interval: root.link === "missing" ? 60000 : 5000
    onTriggered: root.startWatch()
  }

  Process {
    id: askProc
    stdout: SplitParser { onRead: function(line) { root.readEvent(line) } }
    // Exit and stream-finished have no guaranteed order, so each fills in the
    // error if the other left it empty.
    stderr: StdioCollector {
      id: askStderr
      waitForEnd: true
      onStreamFinished: {
        var said = String(text || "").trim()
        if (said !== "" && root.answer === "" && !root.asking && !root.stoppedByUser) root.askError = said.slice(0, 600)
      }
    }
    onExited: function(exitCode) {
      if (exitCode !== 0) root.activity = ""
      root.answered = root.answer !== ""
      if (root.stoppedByUser) {
        root.askError = ""
        root.activity = "Stopped."
        return
      }
      if (exitCode !== 0 && root.answer === "" && root.askError === "") {
        var said = String(askStderr.text || "").trim()
        root.askError = said !== "" ? said.slice(0, 600) : "Omakai could not answer. Try the full chat."
      }
    }
  }

  // A slash command: its output, errors included, is what gets shown. Exit and the end
  // of each stream come in no fixed order, so each of them shows what there is so far.
  function showCommandOutput(exitCode) {
    if (cmdProc.running) return
    var printed = (String(cmdOut.text || "") + String(cmdErr.text || "")).trim()
    output = (printed !== "" ? printed : (cmdFailed ? "The command failed." : "Done.")).slice(0, answerLimit)
  }
  property bool cmdFailed: false

  Process {
    id: cmdProc
    stdout: StdioCollector {
      id: cmdOut
      waitForEnd: true
      onStreamFinished: root.showCommandOutput()
    }
    stderr: StdioCollector {
      id: cmdErr
      waitForEnd: true
      onStreamFinished: root.showCommandOutput()
    }
    onExited: function(exitCode) {
      cmdLimit.stop()
      root.cmdFailed = exitCode !== 0
      root.showCommandOutput()
      // A command may have changed what the settings view lists.
      root.refreshTriggers()
    }
  }

  // A command that waits for something that never comes must not block the popup.
  Timer {
    id: cmdLimit
    interval: 120000
    onTriggered: {
      if (!cmdProc.running) return
      cmdProc.running = false
      root.output = "That took too long and was stopped. Run it in a terminal to see why."
    }
  }

  Process {
    id: triggersProc
    command: root.cli(["trigger", "list", "--json"])
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.readTriggers(text)
    }
  }

  Process {
    id: spacesProc
    command: root.cli(["space", "list", "--json"])
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.readSpaces(text)
    }
  }

  Process {
    id: artifactsProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.readArtifacts(text)
    }
  }

  Process {
    id: modelsProc
    command: root.cli(["model", "list", "--json"])
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.readModels(text)
    }
    onExited: function(exitCode) {
      if (exitCode !== 0 && root.models.length === 0) root.modelError = "Could not list models. Run: omakai model list"
    }
  }

  Process {
    id: useProc
    onExited: function(exitCode) {
      var wanted = root.switchingTo
      root.switchingTo = ""
      if (exitCode !== 0) root.modelError = "Could not switch to " + wanted + ". Run: omakai model use " + wanted
      root.refreshModels()
    }
  }

  // Secret value goes over stdin only, never argv, and is cleared right after write.
  Process {
    id: secretProc
    stdinEnabled: true
    stderr: StdioCollector {
      id: secretErr
      waitForEnd: true
    }
    onStarted: {
      if (root.pendingSecretInput !== "") {
        write(root.pendingSecretInput + "\n")
        root.pendingSecretInput = ""
      }
      stdinEnabled = false
    }
    onExited: function(exitCode) {
      root.pendingSecretInput = ""
      if (exitCode !== 0) {
        var msg = String(secretErr.text || "").trim()
        root.secretError = msg !== "" ? msg.slice(0, 240) : "Could not save secret to vault."
      }
    }
  }

  Timer {
    id: voiceErrorTimer
    interval: 5000
    onTriggered: root.voiceError = ""
  }

  // Local push-to-talk runner: SIGTERM stops recording cleanly so `omakai voice`
  // flushes the WAV header and prints `{"transcript":"..."}`.
  Process {
    id: voiceProc
    stdout: StdioCollector {
      id: voiceOut
      waitForEnd: true
      onStreamFinished: {
        root.voiceOutDone = true
        root.finishVoice()
      }
    }
    stderr: StdioCollector {
      id: voiceErr
      waitForEnd: true
      onStreamFinished: {
        root.voiceErrDone = true
        root.finishVoice()
      }
    }
    onStarted: {
      root.voiceDone = false
      root.voiceOutDone = false
      root.voiceErrDone = false
    }
    onExited: function(exitCode) {
      root.voiceExitCode = exitCode
      root.voiceDone = true
      root.finishVoice()
    }
  }

  // --- bar button -----------------------------------------------------------

  WidgetButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: root.useBrandIcon ? "" : root.glyph
    hasVisualContent: root.useBrandIcon || text !== ""
    fixedWidth: root.useBrandIcon ? Style.bar.iconSlot : -1
    active: root.phase === "waiting_approval" || root.desktopHalted
    dimmed: root.phase === "model_down" || root.phase === "asleep" || root.phase === "stopped" || root.phase === "missing" || root.phase === "starting"
    tooltipText: root.popupOpen ? ""
      : root.desktopHalted ? "Omakai: desktop control paused — click to resume"
      : "Omakai: " + root.plain(root.phaseText)
    onPressed: function(mouseButton) {
      if (mouseButton === Qt.RightButton) {
        if (root.popupOpen && root.view === "menu") root.close()
        else root.showView("menu")
      } else if (mouseButton === Qt.MiddleButton) {
        root.openChat()
      } else {
        if (root.popupOpen && root.view === "ask") root.close()
        else root.showView("ask")
      }
    }

    Image {
      visible: root.useBrandIcon
      anchors.centerIn: parent
      width: Style.bar.iconSize
      height: Style.bar.iconSize
      scale: button.pressScale
      source: root.useBrandIcon ? root.brandBarSvg(button.active && button.useActiveColor ? button.activeColor : button.foreground) : ""
      sourceSize.width: Math.max(32, Math.round(Style.bar.iconSize * 2))
      sourceSize.height: Math.max(32, Math.round(Style.bar.iconSize * 2))
      smooth: true
    }
  }

  // --- popup ----------------------------------------------------------------

  component Label: Text {
    textFormat: Text.PlainText
    color: root.textColor
    font.family: Style.font.family
    font.pixelSize: Style.font.body
    wrapMode: Text.Wrap
  }

  // One clickable row of the quick-action menu.
  component MenuRow: Rectangle {
    id: row
    property string title: ""
    property string detail: ""
    property bool checked: false
    property bool available: true
    signal triggered()

    width: parent ? parent.width : 0
    height: rowText.implicitHeight + Style.space(10)
    radius: Style.cornerRadius
    color: rowMouse.containsMouse && row.available ? Style.hoverFill : "transparent"
    opacity: row.available ? 1 : 0.45

    Column {
      id: rowText
      anchors.verticalCenter: parent.verticalCenter
      anchors.left: parent.left
      anchors.right: mark.left
      anchors.leftMargin: Style.space(8)
      anchors.rightMargin: Style.space(8)
      spacing: Style.space(1)

      Label {
        width: parent.width
        text: row.title
        elide: Text.ElideRight
        wrapMode: Text.NoWrap
      }
      Label {
        width: parent.width
        visible: text !== ""
        text: row.detail
        color: root.dimColor
        font.pixelSize: Style.font.caption
        elide: Text.ElideRight
        wrapMode: Text.NoWrap
      }
    }

    Label {
      id: mark
      anchors.verticalCenter: parent.verticalCenter
      anchors.right: parent.right
      anchors.rightMargin: Style.space(8)
      text: row.checked ? "✓" : ""
      color: Commons.Color.accent
    }

    MouseArea {
      id: rowMouse
      anchors.fill: parent
      hoverEnabled: true
      enabled: row.available
      cursorShape: Qt.PointingHandCursor
      onClicked: row.triggered()
    }
  }

  // A setting with a switch.
  component SwitchRow: Item {
    id: setting
    property string title: ""
    property string detail: ""
    property bool checked: false
    signal toggled()

    width: parent ? parent.width : 0
    height: Math.max(settingText.implicitHeight, settingSwitch.height) + Style.space(8)

    Column {
      id: settingText
      anchors.verticalCenter: parent.verticalCenter
      anchors.left: parent.left
      anchors.right: settingSwitch.left
      anchors.leftMargin: Style.space(8)
      anchors.rightMargin: Style.space(10)
      spacing: Style.space(1)

      Label {
        width: parent.width
        text: setting.title
        wrapMode: Text.NoWrap
        elide: Text.ElideRight
      }
      Label {
        width: parent.width
        text: setting.detail
        color: root.dimColor
        font.pixelSize: Style.font.caption
        wrapMode: Text.NoWrap
        elide: Text.ElideRight
      }
    }
    ToggleSwitch {
      id: settingSwitch
      anchors.verticalCenter: parent.verticalCenter
      anchors.right: parent.right
      checked: setting.checked
      onToggled: setting.toggled()
    }
  }

  // KeyboardPanel, not PopupCard: a PopupCard is an xdg-popup, which only gets keys routed
  // through the bar's own surface, and the bar takes no keyboard focus, so nothing could be
  // typed in it (seen on Omarchy 4.5). KeyboardPanel is a layer surface that takes the keyboard.
  KeyboardPanel {
    id: popup
    anchorItem: root
    bar: root.bar
    owner: root
    open: root.popupOpen
    focusTarget: root.view === "ask" ? input : null
    contentWidth: popup.fittedContentWidth(Style.space(root.view === "menu" ? 360 : 460))
    contentHeight: popup.fittedContentHeight(column.implicitHeight)

    Column {
      id: column
      width: parent.width
      spacing: Style.space(10)

      // The samurai, the name, what is loaded, and what Omakai is doing.
      Item {
        width: parent.width
        height: Math.max(logo.height, names.implicitHeight)

        Image {
          id: logo
          anchors.left: parent.left
          anchors.verticalCenter: parent.verticalCenter
          width: Style.space(34)
          height: Style.space(34)
          source: Qt.resolvedUrl("logo.svg")
          sourceSize.width: 136
          sourceSize.height: 136
          smooth: true
          opacity: root.phase === "idle" || root.phase === "thinking" || root.phase === "waiting_approval" ? 1 : 0.55
        }

        Column {
          id: names
          anchors.left: logo.right
          anchors.leftMargin: Style.space(10)
          anchors.right: headerRight.left
          anchors.rightMargin: Style.space(10)
          anchors.verticalCenter: parent.verticalCenter
          spacing: Style.space(1)

          Label {
            width: parent.width
            text: root.view === "menu" ? "Omakai settings" : "Omakai"
            font.pixelSize: Style.font.title
            font.bold: true
            wrapMode: Text.NoWrap
          }
          Label {
            width: parent.width
            visible: text !== ""
            text: root.modelLine
            color: root.dimColor
            font.pixelSize: Style.font.caption
            wrapMode: Text.NoWrap
            elide: Text.ElideRight
          }
        }

        Row {
          id: headerRight
          anchors.right: parent.right
          anchors.verticalCenter: parent.verticalCenter
          spacing: Style.space(6)

          Button {
            visible: root.link === "ok"
            anchors.verticalCenter: parent.verticalCenter
            text: root.capsuleOpen ? "Hide capsule" : "Capsule"
            bordered: true
            selected: root.capsuleOpen
            onClicked: root.toggleCapsule()
          }

          Rectangle {
            id: pill
            anchors.verticalCenter: parent.verticalCenter
            width: pillRow.implicitWidth + Style.space(16)
            height: pillRow.implicitHeight + Style.space(8)
            radius: height / 2
            color: Qt.rgba(root.phaseColor.r, root.phaseColor.g, root.phaseColor.b, 0.14)

            Row {
              id: pillRow
              anchors.centerIn: parent
              spacing: Style.space(6)

              Rectangle {
                anchors.verticalCenter: parent.verticalCenter
                width: Style.space(7)
                height: Style.space(7)
                radius: width / 2
                color: root.phaseColor

                SequentialAnimation on opacity {
                  running: root.popupOpen && (root.phase === "thinking" || root.phase === "loading")
                  loops: Animation.Infinite
                  alwaysRunToEnd: true
                  NumberAnimation { to: 0.25; duration: 550 }
                  NumberAnimation { to: 1; duration: 550 }
                }
              }
              Label {
                text: root.desktopEmergencyStopped ? "Stopped"
                  : root.desktopPaused ? "Paused"
                  : root.phase === "thinking" ? "Thinking"
                  : root.phase === "waiting_approval" ? "Needs you"
                  : root.phase === "loading" ? "Loading"
                  : root.phase === "asleep" ? "Asleep"
                  : root.phase === "model_down" ? "No model"
                  : root.phase === "stopped" ? "Off"
                  : root.phase === "missing" ? "Not installed"
                  : root.phase === "starting" ? "Connecting"
                  : "Ready"
                font.pixelSize: Style.font.caption
                wrapMode: Text.NoWrap
              }
            }
          }
        }
      }

      // Not installed, or the daemon is not running.
      Label {
        width: parent.width
        visible: root.phase === "missing"
        text: "The omakai command was not found. Install Omakai, then this widget picks it up by itself."
      }
      Column {
        width: parent.width
        visible: root.phase === "stopped"
        spacing: Style.space(6)

        Label {
          width: parent.width
          text: "The Omakai daemon is not running."
        }
        Button {
          text: "Start Omakai"
          bordered: true
          onClicked: {
            root.run(["daemon", "start"])
            root.startWatch()
          }
        }
      }

      // Desktop control paused or emergency stopped, resumable from either view.
      Rectangle {
        visible: root.link === "ok" && root.desktopHalted
        width: column.width
        height: desktopPausedBody.implicitHeight + Style.space(16)
        radius: Style.cornerRadius
        color: Qt.rgba(Commons.Color.urgent.r, Commons.Color.urgent.g, Commons.Color.urgent.b, 0.12)
        border.width: 1
        border.color: Qt.rgba(Commons.Color.urgent.r, Commons.Color.urgent.g, Commons.Color.urgent.b, 0.50)

        Column {
          id: desktopPausedBody
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.verticalCenter: parent.verticalCenter
          anchors.margins: Style.space(8)
          spacing: Style.space(5)

          Label {
            width: parent.width
            text: root.desktopEmergencyStopped ? "Desktop control emergency stopped" : "Desktop control paused"
            font.bold: true
          }
          Label {
            width: parent.width
            text: root.desktopEmergencyStopped
              ? "Computer input is blocked until you resume."
              : "Computer input is paused until you resume."
            color: root.dimColor
            font.pixelSize: Style.font.bodySmall
          }
          Button {
            text: "Resume"
            bordered: true
            selected: true
            onClicked: root.resumeDesktop()
          }
        }
      }

      // Approvals, answerable from either view.
      Repeater {
        model: root.link === "ok" ? root.approvals : []

        Rectangle {
          id: approval
          required property var modelData
          width: column.width
          height: approvalBody.implicitHeight + Style.space(16)
          radius: Style.cornerRadius
          color: Qt.rgba(Commons.Color.urgent.r, Commons.Color.urgent.g, Commons.Color.urgent.b, 0.10)
          border.width: 1
          border.color: Qt.rgba(Commons.Color.urgent.r, Commons.Color.urgent.g, Commons.Color.urgent.b, 0.45)

          Column {
            id: approvalBody
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            anchors.margins: Style.space(8)
            spacing: Style.space(5)

            Label {
              width: parent.width
              text: !root.approvalAllowsAlways(approval.modelData) ? "Omakai wants to run (always asks)" : "Omakai wants to run"
              color: root.dimColor
              font.pixelSize: Style.font.caption
            }
            Label {
              width: parent.width
              text: String(approval.modelData.summary || approval.modelData.tool || "")
              font.bold: true
            }
            Label {
              width: parent.width
              visible: text !== ""
              text: String(approval.modelData.reason || "")
              color: root.dimColor
              font.pixelSize: Style.font.bodySmall
            }
            Row {
              spacing: Style.space(6)

              Button {
                text: "Allow"
                bordered: true
                selected: true
                onClicked: root.approve(approval.modelData.id, "allow")
              }
              Button {
                visible: root.approvalAllowsAlways(approval.modelData)
                text: "Always"
                bordered: true
                onClicked: root.approve(approval.modelData.id, "always")
              }
              Button {
                text: "Deny"
                bordered: true
                onClicked: root.approve(approval.modelData.id, "deny")
              }
            }
          }
        }
      }

      // Pending Secure Store requests, answerable with a masked prompt right in the popup.
      Repeater {
        model: root.link === "ok" ? root.secretRequests : []

        Rectangle {
          id: secretCard
          required property var modelData
          property bool saveToVault: true
          width: column.width
          height: secretBody.implicitHeight + Style.space(16)
          radius: Style.cornerRadius
          color: Qt.rgba(Commons.Color.accent.r, Commons.Color.accent.g, Commons.Color.accent.b, 0.10)
          border.width: 1
          border.color: Qt.rgba(Commons.Color.accent.r, Commons.Color.accent.g, Commons.Color.accent.b, 0.45)

          Column {
            id: secretBody
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            anchors.margins: Style.space(8)
            spacing: Style.space(6)

            Label {
              width: parent.width
              text: "Secure Store"
              color: Commons.Color.accent
              font.bold: true
              font.pixelSize: Style.font.caption
            }
            Label {
              width: parent.width
              text: String(secretCard.modelData.prompt || ("Enter secret for " + String(secretCard.modelData.name || "vault")))
              font.bold: true
            }
            Label {
              width: parent.width
              visible: text !== ""
              text: {
                var parts = []
                if (secretCard.modelData.origin) parts.push(String(secretCard.modelData.origin))
                if (secretCard.modelData.env_var) parts.push("$" + String(secretCard.modelData.env_var))
                return parts.join(" · ")
              }
              color: root.dimColor
              font.pixelSize: Style.font.bodySmall
            }
            TextField {
              id: secretUserInput
              width: parent.width
              visible: String(secretCard.modelData.kind || "") === "login" || Boolean(secretCard.modelData.username)
              text: String(secretCard.modelData.username || "")
              placeholderText: "Username or email (optional)"
            }
            TextField {
              id: secretValueInput
              width: parent.width
              echoMode: TextInput.Password
              placeholderText: String(secretCard.modelData.kind || "") === "login" ? "Enter password (masked)" : "Enter secret (masked)"
              onAccepted: {
                if (text.trim() !== "") {
                  var val = text
                  text = ""
                  root.respondSecret(secretCard.modelData, val, secretUserInput.text, secretCard.saveToVault)
                }
              }
            }
            Button {
              text: secretCard.saveToVault ? "[x] Save to secure credentials store" : "[ ] Use once (session only)"
              bordered: true
              fontSize: Style.font.bodySmall
              onClicked: secretCard.saveToVault = !secretCard.saveToVault
            }
            Label {
              width: parent.width
              visible: root.secretError !== ""
              text: root.secretError
              color: Commons.Color.urgent
              font.pixelSize: Style.font.bodySmall
            }
            Row {
              spacing: Style.space(6)

              Button {
                text: secretCard.saveToVault ? "Save & Continue" : "Use Once"
                bordered: true
                selected: true
                onClicked: {
                  if (secretValueInput.text.trim() !== "") {
                    var val = secretValueInput.text
                    secretValueInput.text = ""
                    root.respondSecret(secretCard.modelData, val, secretUserInput.text, secretCard.saveToVault)
                  } else {
                    root.secretError = "Enter a secret or press Cancel."
                  }
                }
              }
              Button {
                text: "Cancel"
                bordered: true
                onClicked: {
                  secretValueInput.text = ""
                  root.cancelSecret(secretCard.modelData.id)
                }
              }
            }
          }
        }
      }

      // --- ask ---

      Column {
        width: parent.width
        visible: root.view === "ask" && root.link === "ok"
        spacing: Style.space(8)

        Column {
          width: parent.width
          visible: root.phase === "model_down"
          spacing: Style.space(6)

          Label {
            width: parent.width
            text: "The model is stopped. It loads again when you ask something, or you can choose another one."
            color: root.dimColor
            font.pixelSize: Style.font.bodySmall
          }
          Button {
            text: "Choose a model"
            bordered: true
            onClicked: root.showView("menu")
          }
        }

        TextField {
          id: input
          width: parent.width
          placeholderText: root.asking ? "Answering… you can type the next one" : root.phase === "loading" ? "Loading the model, type away…" : "Ask anything, or / for commands"
          onAccepted: if (root.submit(text)) text = ""
          Keys.onEscapePressed: root.close()
        }

        // What was asked.
        Row {
          width: parent.width
          spacing: Style.space(6)
          visible: root.question !== ""

          Label {
            text: "›"
            color: Commons.Color.accent
            font.bold: true
          }
          Label {
            width: parent.width - Style.space(16)
            text: root.question
            color: root.dimColor
            maximumLineCount: 2
            elide: Text.ElideRight
          }
        }

        Flickable {
          id: answerFlick
          width: parent.width
          height: Math.min(answerText.implicitHeight, Style.space(300))
          visible: root.answer !== "" || root.output !== ""
          contentWidth: width
          contentHeight: answerText.implicitHeight
          clip: true
          boundsBehavior: Flickable.StopAtBounds
          // Follow the answer while it streams.
          onContentHeightChanged: if (root.asking) contentY = Math.max(0, contentHeight - height)

          Label {
            id: answerText
            width: answerFlick.width
            // Models answer in Markdown (bold, lists); a command's output is shown as it is.
            textFormat: root.output !== "" ? Text.PlainText : Text.MarkdownText
            text: root.output !== "" ? root.output : root.markdownSafe(root.answer)
            font.pixelSize: root.output !== "" ? Style.font.bodySmall : Style.font.body
            wrapMode: root.output !== "" ? Text.WrapAnywhere : Text.Wrap
          }
        }

        Label {
          width: parent.width
          visible: text !== ""
          text: root.activity !== "" ? "⋯ " + root.activity : (cmdProc.running ? "⋯ running" : "")
          color: root.dimColor
          font.pixelSize: Style.font.bodySmall
          maximumLineCount: 1
          elide: Text.ElideRight
          wrapMode: Text.NoWrap
        }

        Label {
          width: parent.width
          visible: text !== ""
          text: root.askError
          color: Commons.Color.urgent
        }

        PanelSeparator {
          foreground: root.textColor
        }

        Item {
          width: parent.width
          height: actions.implicitHeight

          Row {
            id: actions
            anchors.left: parent.left
            spacing: Style.space(6)

            Button {
              visible: root.asking
              text: "Stop"
              bordered: true
              onClicked: root.stopAsking()
            }
            Button {
              visible: root.lastArtifact !== null
              text: root.lastArtifact ? "Open " + String(root.lastArtifact.name) + "." + String(root.lastArtifact.format || "md") : "Open"
              bordered: true
              onClicked: root.openArtifact(root.lastArtifact)
            }
            Button {
              text: root.answered ? "Continue in chat" : "Open chat"
              bordered: true
              onClicked: root.openChat()
            }
            Button {
              visible: root.question !== "" && !root.asking
              text: "New"
              bordered: true
              onClicked: root.slash("new")
            }
          }
          Button {
            anchors.right: parent.right
            text: "Settings"
            onClicked: root.showView("menu")
          }
        }
      }

      // --- settings ---

      Column {
        width: parent.width
        visible: root.view === "menu" && root.link === "ok"
        spacing: Style.space(2)

        PanelSectionHeader {
          text: "MODEL"
          foreground: root.textColor
        }

        Label {
          width: parent.width
          visible: root.models.length === 0 && root.modelError === ""
          text: modelsProc.running ? "Looking for models…" : "No models found. Add one with: omakai model add <source>"
          color: root.dimColor
        }

        Repeater {
          model: root.showUnfit ? root.models : root.fitModels

          MenuRow {
            required property var modelData
            title: String(modelData.name) + (root.switchingTo === String(modelData.name) ? "  (switching…)" : "")
            detail: root.modelDetail(modelData)
            checked: modelData.active === true
            available: !modelData.unfit_reason && root.switchingTo === ""
            onTriggered: root.useModel(modelData.name)
          }
        }

        MenuRow {
          visible: root.unfitCount > 0
          title: root.showUnfit ? "Hide models that do not fit" : root.unfitCount + " more that do not fit this machine"
          detail: root.showUnfit ? "" : "Click to list them with the reason"
          onTriggered: root.showUnfit = !root.showUnfit
        }

        Label {
          width: parent.width
          visible: text !== ""
          text: root.modelError
          color: Commons.Color.urgent
        }

        Item { width: 1; height: Style.space(6) }
        PanelSectionHeader {
          text: "BEHAVIOUR"
          foreground: root.textColor
        }

        Label {
          width: parent.width
          text: "Before a change"
          color: root.dimColor
          font.pixelSize: Style.font.caption
        }
        Repeater {
          model: root.approvalModes

          MenuRow {
            required property var modelData
            enabled: !root.desktopActing
            title: modelData.title
            detail: modelData.detail
            checked: root.approvalMode === modelData.mode
            onTriggered: if (!checked && !root.desktopActing) root.run(["mode", modelData.mode])
          }
        }
        Label {
          width: parent.width
          // A mode from a newer daemon: say what it is called instead of marking none.
          visible: root.approvalModes.every(function(m) { return m.mode !== root.approvalMode })
          text: "Mode is " + root.approvalMode + ". Pick one above to change it."
          color: root.dimColor
          font.pixelSize: Style.font.caption
        }
        SwitchRow {
          title: "Keep the model loaded"
          detail: root.alwaysOn ? "Always on: uses memory all the time" : "Sleeps while unused, wakes when you open this"
          checked: root.alwaysOn
          onToggled: root.run(["model", "keep", root.alwaysOn ? "smart" : "always"])
        }

        Item { width: 1; height: Style.space(6) }
        PanelSectionHeader {
          text: root.activeSpace !== "" ? "SPACES  ·  ◆ " + root.activeSpace : "SPACES"
          foreground: root.textColor
        }

        Label {
          width: parent.width
          visible: root.spaces.length === 0
          text: "No spaces yet. Create one with: omakai space new <name>"
          color: root.dimColor
          font.pixelSize: Style.font.bodySmall
        }

        Repeater {
          model: root.spaces

          MenuRow {
            required property var modelData
            title: "◆ " + String(modelData.name)
            detail: String(modelData.artifacts || 0) + " artifacts" + (modelData.description ? " · " + String(modelData.description) : "")
            checked: root.activeSpace === String(modelData.name)
            onTriggered: root.selectSpace(modelData.name)
          }
        }

        Repeater {
          model: root.spaceArtifacts

          MenuRow {
            required property var modelData
            title: "  " + String(modelData.name) + "." + String(modelData.format || "md") + " (v" + String(modelData.version || 1) + ")"
            detail: String(modelData.title || "")
            onTriggered: root.openArtifact(modelData)
          }
        }

        Item { width: 1; height: Style.space(6) }
        PanelSectionHeader {
          text: "TRIGGERS"
          foreground: root.textColor
        }

        Label {
          width: parent.width
          visible: root.triggers.length === 0
          text: "Nothing is scheduled. Ask for it: \"every 3 days clean my Downloads\"."
          color: root.dimColor
          font.pixelSize: Style.font.bodySmall
        }

        Repeater {
          model: root.triggers

          MenuRow {
            required property var modelData
            title: String(modelData.name)
            detail: root.triggerDetail(modelData)
            checked: modelData.enabled !== false
            // A click pauses or resumes it.
            onTriggered: {
              root.run(["trigger", modelData.enabled === false ? "enable" : "disable", String(modelData.name)])
              triggerRefresh.restart()
            }
          }
        }

        PanelSeparator {
          foreground: root.textColor
        }

        Item {
          width: parent.width
          height: menuActions.implicitHeight

          Row {
            id: menuActions
            anchors.left: parent.left
            spacing: Style.space(6)

            Button {
              text: "Ask"
              bordered: true
              onClicked: root.showView("ask")
            }
            Button {
              text: "Open chat"
              bordered: true
              onClicked: root.openChat()
            }
          }
          Button {
            anchors.right: parent.right
            visible: root.asking || (root.status && root.status.busy_sessions && root.status.busy_sessions.length > 0)
            text: "Stop task"
            bordered: true
            onClicked: root.stopEverything()
          }
        }
      }
    }
  }

  // Give the CLI a moment to write the change before the list is read again.
  Timer {
    id: triggerRefresh
    interval: 400
    onTriggered: root.refreshTriggers()
  }

  DesktopOverlay {
    id: desktopOverlayItem
    status: root.status
    phase: root.phase
    approvals: root.approvals
    secretRequests: root.secretRequests
    approvalMode: root.approvalMode
    capsuleOpen: root.capsuleOpen
    voiceListening: root.voiceListening
    voiceTranscribing: root.voiceStopping
    voiceError: root.voiceError
    activity: root.activity
    answer: root.answer
    output: root.output
    askError: root.askError
    asking: root.asking
    modelName: root.modelName
    onAsk: function(text) { root.submit(text) }
    onApprove: function(id, decision) { root.approve(id, decision) }
    onSetMode: function(mode) { root.setApprovalMode(mode) }
    onStop: root.stopFromCapsule()
    onResume: root.resumeDesktop()
    onToggleVoice: root.toggleVoice()
    onDoShowMe: root.runAsk("Go ahead and perform the numbered steps you just highlighted.")
    onCloseCapsule: root.capsuleOpen = false
  }
}
