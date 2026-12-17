# JettSR Design Direction

- **Surface Mode:** Operate (compact native Windows desktop instrument; speed, scanability, and zero GPU waste when hidden outrank decorative expression).
- **Identity:** Precision Broadcast Instrument — derived directly from the machined carbon-slate squircle, brushed titanium jet-chevron, viewfinder brackets, and single signal-vermilion recording dot in `assets/jettsr_icon.png`.
- **Palette (2 core neutrals + 1 brand accent):**
  - Carbon surfaces: `#0D1015` canvas, `#141921` instrument panels, `#1C232E` controls, `#283241` 1px machined dividers (reason: low-glare dark workspace matching dual-monitor/gaming environments).
  - Titanium foregrounds: `#EEF2F6` primary text (15.8:1 contrast), `#98A6B8` secondary labels (7.1:1 contrast, exceeding WCAG AA 4.5:1).
  - Brand accent: `#E5392D` signal vermilion (reason: universally communicates armed/recording broadcast state and ties directly to the icon focal dot; never used decoratively).
  - Semantic status: `#22C55E` active healthy encoder, `#F59E0B` genuine hardware warning only.
- **Typography:** Single native sans hierarchy for controls and headings; monospace reserved strictly for live numeric telemetry (`FPS`, `Encode ms`, `Write MB/s`, `RAM MiB`) and file paths so digits align without jitter.
- **Layout:** Compact non-scrolling `500x518` instrument layout (Header with `?` Help toggle -> Primary Action Strip -> Live Telemetry Readout -> Tabbed Settings `Capture | Video | Audio` -> Status Footer). Main controls carry zero explanatory paragraphs; shortcuts, setting guides, and AI/MCP setup live inside the `?` view (`F1` / `Esc`).
- **Zero-Cost Hidden Behavior:** Closing the window hides cleanly to the Windows system tray and halts UI rendering (0% GPU while gaming). `--tray` skips creating any OpenGL/UI context altogether (~10 MiB idle RAM).
