# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

Design work starts with the **web admin** (`src/web/`: plain HTML/CSS/JS embedded in `farlink-server`, no build step).
The desktop app (`farlink`, native egui on Linux and Windows, `src/viewer.rs`) is the same product and
should not contradict the web admin, but it is not the current focus.

## Users

- **Primary: one IT administrator at a small company** who looks after its PCs and servers, on the order of
  10–100 computers. They check on the computers, step in to help, keep the fleet healthy and fix things
  remotely, usually alone and often between other tasks.
- **Secondary: the company's employees ("people", role User)**. They are non-technical, sign in only to reach the
  computer(s) assigned to them and see none of the technical detail (`server::only_for_user`).
- **Also: an AI assistant** (Claude through `farlink mcp`) acting for the administrator. It is a client of
  the relay rather than a web admin user, but it appears in the web admin (the "MCP" tag, the audit log).

## Product Purpose

The company runs its own remote desktop and its own fleet care. One relay that the company owns lets
the administrator see, control and look after every company computer from a browser or the desktop app,
with no third-party cloud. Success: the administrator knows at a glance which computers need attention,
gets there in a click, and can always tell afterwards who did what.

## Positioning

What TeamViewer, AnyDesk or RustDesk can't truthfully claim, all at once:

- **Self-hosted, own relay**: no third-party cloud and no licence fees. The company keeps its data and its audit log.
- **Fleet health in one place**: disk health, UPS batteries, activity history ("when is it used"),
  programs used, Wake-on-LAN, restart/shut down and host updates sit next to the remote screen.
- **An AI assistant as a first-class operator**: `farlink mcp` lets Claude see and act on the computers.
- **Accountability**: an audit log of who did what (never what was typed, copied or shown), and a notice
  to the person at the computer whenever someone starts watching it.

## Operating Context

- The web admin pages are Computers `/`, Users `/users` (accounts, temporary links, connected now),
  Installation logs `/logs`, Audit log `/audit` and Version `/version`, plus the browser viewer `/view/…` and the install and message
  pages. Every admin page shares one top bar (`header.html`) that shows live session counts.
- The main workflow is a dense computer table (status, system, activity, disk/UPS marks, tags, in-use)
  with row menus for everything else (screen, files, wake, history, programs used, uninstall, logs).
- Administrators also use the desktop app and an MCP client alongside the web admin.
- Employees mostly arrive through a personal install link or a temporary link, and then see only their own computer.

## Capabilities and Constraints

- Plain JS with no framework and no build step. Pages are embedded with `include_str!`.
- Strict CSP (`security_headers`): no external scripts, fonts or other resources. Everything ships inside the binary.
- Permissions are enforced on the relay, so the UI only reflects them. People must never see technical details,
  notes or tags.
- Terminology: the program on remote computers is the **Farlink host** (never "helper" in anything people
  read). Other terms are "computer", "people" / "person", "temporary link", "view only" / "control" and "relay".
- Copy is short, plain words, written for a non-specialist where people can see it.

## Brand Commitments

- Name: **Farlink**. The icon is a purple tile with a white monitor and a pointer (`src/web/icon.svg`, kept in step with
  `src/tray/icon.rs`).
- The voice is plain, literal and calm. It names things by what they do ("Wake up", "When it is used…",
  "Programs used…").
- **Change carefully**: the user wants valuable, targeted improvements to the web admin, not a redesign.
  Keep the current look, structure and copy unless a change clearly earns its place.

## Evidence on Hand

- The live product itself: the web admin in `src/web/` and the app screenshots in `shots/`.
- README.md and INSTALL-SERVER.md describe the features in user terms.
- There are no testimonials, customer logos or usage metrics. Don't invent any.
- Never put real relay names, addresses or company computer names into the repo or into examples.

## Product Principles

1. **Attention first**: show at a glance which computers need the administrator (offline, warnings,
   in use, new) before anything else.
2. **One click to act**: the common jobs (control, view, files, wake) stay one step from the computer's row.
3. **Trust is visible**: who is connected, how and what was done is always findable. Respect the person at the
   computer.
4. **Plain words, no jargon for people**: employees see only what they need. Administrators get detail
   on demand.
5. **Evolve, don't replace**: make targeted improvements that keep what already works.

## Accessibility & Inclusion

No formal standard has been set. Existing signals to keep: `lang="en"` on every page, visible focus rings,
`prefers-reduced-motion` honoured for the "located" animation.
