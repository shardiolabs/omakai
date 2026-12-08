-- Omakai's Hyprland additions. install.sh appends these lines to
-- ~/.config/hypr/bindings.lua between two marker comments, with @KEYS@ replaced
-- by the chosen keys (default: SUPER + ALT + O; Omarchy binds SUPER + SHIFT + O
-- to Obsidian and SUPER + CTRL + O to the menu). uninstall.sh removes the block.
--
-- Each line is wrapped in pcall, so an Omarchy release without o.window or
-- o.bind skips it instead of breaking the rest of your Hyprland config.
pcall(function() o.window("^org\\.omakai\\..*$", { float = true }) end) -- Omakai's terminals float, centred and sized like Omarchy's own;
pcall(function() o.window("^org\\.omakai\\..*$", { center = true }) end) -- one rule per effect, as Omarchy's own rules are written
pcall(function() o.window("^org\\.omakai\\..*$", { size = { 1100, 720 } }) end)
pcall(function() o.bind("@KEYS@", "Omakai", "omarchy-launch-or-focus-tui --app-id=org.omakai.chat omakai") end) -- chat keybinding; change the keys here
