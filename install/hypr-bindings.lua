-- Omakai's Hyprland additions. install.sh appends these lines to
-- ~/.config/hypr/bindings.lua between two marker comments, with @KEYS@ replaced
-- by the chosen keys (default: SUPER + ALT + O; Omarchy binds SUPER + SHIFT + O
-- to Obsidian, SUPER + CTRL + O to the menu, SUPER + ESCAPE to the System menu,
-- and SUPER + SHIFT + SPACE to Toggle top bar). uninstall.sh removes the block.
--
-- @OMAKAI@ is replaced by the full path of the installed omakai, as the unit's
-- ExecStart is: Hyprland runs a binding with the PATH it was started with, which
-- often has no ~/.local/bin, and the emergency stop must work all the same.
--
-- Each line is wrapped in pcall, so an Omarchy release without o.window or
-- o.bind skips it instead of breaking the rest of your Hyprland config.
pcall(function() o.window("^org\\.omakai\\..*$", { float = true }) end) -- Omakai's terminals float, centred and sized like Omarchy's own;
pcall(function() o.window("^org\\.omakai\\..*$", { center = true }) end) -- one rule per effect, as Omarchy's own rules are written
pcall(function() o.window("^org\\.omakai\\..*$", { size = { 1100, 720 } }) end)
pcall(function() o.bind("@KEYS@", "Omakai", "omarchy-launch-or-focus-tui --app-id=org.omakai.chat omakai") end) -- chat keybinding; change the keys here
pcall(function() o.bind("SUPER + ALT + ESCAPE", "Omakai emergency stop", "@OMAKAI@ stop") end) -- pause desktop control and cancel running turns
pcall(function() o.bind("SUPER + SHIFT + ALT + O", "Omakai capsule", "omarchy-shell omakai capsule") end) -- toggle the floating desktop capsule; change the keys here
