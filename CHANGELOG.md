# Changelog

## 0.9.0 - 2026-12-21

- Much less work in the background. The rewind recorder reads back only the
  parts of the screen that changed, builds each picture from the last one,
  and sleeps until something is due instead of waking ten times a second. A
  blinking caret no longer keeps it at its busy pace. On a busy desktop it
  went from about 15% of one core to under 2%, and from 460 MB to 150 MB.
- GIFs are off until turned on in Settings. Keeping the screen 30 times a
  second costs processor time while anything moves, so the panel asks
  before it turns them on. Anyone who saved settings before keeps their GIF
  length.
- Recorded changes older than the GIF length are let go even when the
  screen stays still, and a closed card lets go of the capture it held.
- Snap knows the parts of applications: buttons, menu items, tabs, list
  rows, pictures, panels. It asks Windows what is under the cursor and
  checks the answer against the frozen picture, so only what is on screen
  is offered. The outline appears at once from the pixels and settles on
  the part a moment later; `Tab` steps out through what holds it. Web
  browsers are left to the pixels for now. Open menus and tooltips are too.
- From the pixels alone, where Windows knows nothing (games, photos,
  videos, remote desktops), snap now follows gradients, stops at shadows,
  and finds boxes inside boxes.
- While dragging a selection, its edges prefer the edges of parts found so
  far.
- `bruma elements X Y` lists what Windows reports at a point of the screen.
- Filled boxes and ellipses: press `R` (or `E`) again. Nothing beneath a
  filled box shows, in the picture or in the saved file.
- Any colour: click the ink on the strip for the colour panel, press `I` to
  take a colour from the picture, or type `#` and its code. `7` is the
  colour you picked last.
- A saved file keeps the capture so it can be edited again. It used to keep
  it whole, so what a blur or the private text mask hid could be taken back
  out of the file. Now what they hide is gone from the file too; those
  drawings can no longer be removed when the file is edited again.
- The list of keys (`F1`) no longer runs one column into the other.
- The tray icon no longer piles up: each start replaces the icon a copy that
  stopped without closing left behind, and leftover icons are cleared.

## 0.8.0 - 2026-11-28

- Web addresses and QR codes on the frozen screen get a light underline.
  Pointing at one shows a "Copy link" button, and the card after a capture
  offers the link in the chosen area. Text recognition and QR reading run on
  the computer, after the overlay is up; taking the screenshot never waits.
- "Find links and QR codes" in Settings (`links` in the settings file) turns
  this off.
- The strip has a "Copy text" button next to Copy: it reads the text in the
  selection onto the clipboard (the same as `X`).

## 0.7.3 - 2026-11-27

- On Windows 11, where `PrintScreen` opens the Snipping Tool by default, it
  opens Bruma instead. The Windows setting is left as it is.
- Games on HDR monitors, and on a computer with a monitor turned on its side,
  are no longer captured black.
- The overlays of graphics drivers and chat programs, which cover the screen
  unseen, no longer make Bruma think a game is running.
- A game that runs at a lower resolution than the desktop: the overlay is
  centred once Windows puts the desktop back.
- Each person on a computer gets their own task for running as administrator,
  and an account that is not an administrator itself is told so.
- A save folder on a mapped network drive works while running as
  administrator.
- If Bruma stops unexpectedly it leaves a note (`crash.log`, next to the
  history) and starts again.
- Rewind and GIF memory grow with 4K and larger screens so the seconds asked
  for are kept, within a sixteenth of the computer's memory. On battery GIFs
  are recorded at fifteen pictures a second, and not at all with the battery
  saver on.
- The keyboard hook is only in place while a game or a film fills the screen,
  or while Windows would otherwise take `PrintScreen`.
- After a game run as administrator could only be copied whole, Bruma says
  once how to choose an area over such games.
- `bruma doctor`, and "Copy a report for a bug" in the tray menu.

## 0.7.2 - 2026-11-27

- `PrintScreen` answers at once on a busy machine. With every core taken by a
  game it could take seconds, or not answer at all.
- It works in full-screen games, including ones run as administrator (anti-
  cheat often starts them so): the selection opens over the game, and you're
  returned to the game afterwards. Setup asks Windows once to let Bruma run as
  administrator for this; say no and it runs as before.
- Where nothing can be shown over a game, the screen is copied at once and a
  shutter sound plays.
- While a game or a film fills the screen, Bruma gives back the memory it
  keeps for rewind and GIFs.
- `bruma quit` stops the running Bruma.

## 0.7.1 - 2026-11-26

- A Bruma that was ended without closing no longer leaves its icon behind in
  the notification area; the next start removes it.
- The tray icon is sharper at small sizes, with the dot in the middle.

## 0.7.0 - 2026-11-26

- Choosing an area copies it straight away. Click the preview card to open it
  again and draw on it, or hold Shift as you let go to stay open. Picking a
  tool before choosing also keeps it open. "Copy as soon as an area is
  chosen" in Settings turns this off.
- GIFs are recorded at thirty pictures a second, for up to ten seconds ("GIF
  length" in Settings). Only what changes on screen is kept.
- A GIF plays before it is saved: trim it with the bar under it, draw on it,
  and the drawings go on every frame. It is copied as a file, so it pastes
  into chats.
- Snap finds the larger parts of a window too: the page of a browser, the body
  of a site, the text of an editor. `Tab` steps out from the box under the
  pointer to the part around it and then the window; `Shift+Tab` steps back.
- The screen around a selection is no longer blurred, only a little darker.
- The intro is lighter: only the crop marks and the dot.

## 0.6.0 - 2026-11-26

- Settings have their own panel: right-click the tray icon, then Settings, or
  run `bruma settings`. Changes apply at once, the hotkey included.
- The tray menu is Bruma's own, in the same style as the rest.
- A short intro the first time Bruma starts.
- Clicks on the tray icon are no longer sometimes ignored.
- Uninstalling while Bruma is running now removes it completely.

## 0.5.3 - 2026-11-26

First public release.

- Region, window and full-screen capture from a frozen screen.
- Rewind: step back through the last few seconds, select what changed (`W`),
  save them as a GIF (`K`), or make a before/after picture (`J`).
- Snap to boxes, pictures and edges found in the pixels.
- Drawing tools: arrow, line, rectangle, ellipse, pen, highlighter, text,
  numbered steps, blur, focus, ruler.
- Blur private text (`M`) and copy text (`X`) using Windows text recognition.
- Scrolling capture, frame, pin, colour picker, preview card.
- History with text search.
- PNG files that keep their drawings and can be reopened with `bruma edit`.
- A setup program, `bruma-setup.exe`, that installs for the current user
  without administrator rights, and a one-line install from PowerShell.
