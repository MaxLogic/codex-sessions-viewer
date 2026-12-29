# Accessibility Verification

Accessibility checks are part of the normal verification path for UI work.

Run the smoke and regression suite from the Flutter app directory:

```powershell
cd app
flutter test test/accessibility
```

The suite covers:

- Semantic labels for important command buttons and icon-style action menus.
- Keyboard reachability for main navigation, session table discovery, conversation index navigation, and focus-reader jumps.
- Collapsed tool-output labels that avoid exposing large tool logs by default.
- Table equivalents for usage charts.
- High-contrast focus indicator configuration.
- Guardrails against exposing an entire conversation as one large accessible node.

When adding a new UI surface, prefer a focused accessibility regression test in
`app/test/accessibility/` for any new navigation, action, chart, table, or
conversation rendering behavior.

For Windows releases, also run the packaged-app UI Automation check and the
manual NVDA pass in [accessibility release checks](accessibility-release-check.md).
Flutter semantics tests verify the widget tree; they do not establish what the
Windows accessibility bridge exposes or what NVDA speaks.

## Linux and macOS release checks

Use the packaged viewer in a disposable desktop profile. Load synthetic
sessions with two projects, different models, a subagent and a long tool
result. Record the commit, package hash, OS, desktop, display scaling and
screen reader version. Keep private sessions out of recordings.

### Linux with Orca

- [ ] Enable desktop accessibility and start Orca before opening the viewer.
      Record whether the session uses X11 or Wayland. Check that Orca
      announces the window, the active screen and the first focused control.
- [ ] Use Tab and Shift+Tab to reach Project, Model, Platform and Origin.
      Listen for each button's name and current value. Open a menu with
      Space, move with arrows and select with Enter. Verify the spoken value,
      filtered rows and focus return. Repeat with Escape to cancel.
- [ ] Open a session by keyboard. Check that Orca reads one message at a
      time, identifies collapsed tool output and reads its contents only
      after expansion. Return to the list and confirm the selected row.

### macOS with VoiceOver

- [ ] Enable Keyboard navigation and start VoiceOver with Command+F5.
      Open the viewer and check the window title and initial focus.
      Use the configured VoiceOver modifier (VO) with Left and Right Arrow
      to find the filter buttons. Listen for their names and current values.
- [ ] Use VO+Space to open a filter, select a different value and verify
      the spoken selection and matching rows. Cancel another menu with
      Escape and check that focus returns to its button.
- [ ] Use VO+Shift+Down Arrow to interact with a session group and
      VO+Shift+Up Arrow to leave it. Verify that messages are individually
      reachable and long tool output stays collapsed until activated.

On each system repeat the keyboard checks at increased scaling and high
contrast. Verify visible focus and access to the usage chart's table.
Record keyboard, accessibility tree and actual speech results separately,
including the failing action and observed words for any speech defect.
Leave speech pending until someone hears it or checks a speech recording.
