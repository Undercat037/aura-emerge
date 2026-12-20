aura-emerge profile tree 1.0
============================

Layered selection, Gentoo-style: an init system is one directory layer,
the session and GPU combos are further layers on top. Every dir with
profile files is a selectable profile - even with specialized subdirs
below it (like Gentoo's desktop/ + desktop/gnome/). `parent` chains pull
in the shared layers (parents first, leaf last).

Linear chain: base -> desktop -> (wm/<wm> | de/<de>) -> [noctalia] ->
[gpu]. DE and WM namespaces are separate; noctalia is an optional extra
level, never a name prefix.

  1.0/
    layers/wm/...            pure WMs: hyprland, niri, sway, river
                             (compositor + portals only, no shell)
    layers/shell/noctalia    noctalia shell v5 (package noctalia)
    layers/de/...            full DEs: kde, gnome, xfce, lxqt, cosmic
    layers/gpu/...           GPU combos (amd-nvidia-open, amd-amd,
                             intel-nvidia, intel-amd) - not selectable
    <init>/base              clean tty-only profile (INIT=, init stack,
                             services map, repos/provision data)
    <init>/server            server: openssh, cronie, logrotate
    <init>/desktop           graphics session (mesa, pipewire, sddm, NM);
                             everything graphical hangs below it
    desktop/wm/<wm>          pure WM leaf; selectable as-is (open-source
                             drivers); DM glue per init (greetd /
                             greetd-<init>, sddm-<init>, gdm-<init>)
                             lives in the leaf
    desktop/wm/niri/noctalia optional noctalia shell add-on on top of
                             the niri leaf (parent chain: leaf + layer;
                             niri only - noctalia targets niri upstream)
    desktop/de/<de>          full DE leaf (kde, gnome, xfce, lxqt,
                             cosmic)
    .../<leaf>/<gpu>         optional GPU combo leaf under any session
                             leaf (VIDEO_CARDS + driver masks); pick it
                             only for dedicated GPU setups, e.g.
                             .../wm/niri/noctalia/amd-nvidia-open
    custom/base              user zone: seeded once, kept across package
                             updates (pacman backup=); cp any profile in

Session composition:
  desktop/wm/<wm>           = desktop + layers/wm/<wm>
  desktop/wm/niri/noctalia  = + layers/shell/noctalia (optional add-on,
                              niri only)
  desktop/de/<de>           = desktop + layers/de/<de>

Files per profile dir:
  packages       *pkg = @system (protected from --depclean/-C)
  package.mask   rival init stacks / driver variants; -atom unmask (PMS)
  make.defaults  INIT= (switch trigger), ARCH, VIDEO_CARDS
  init.packages  the init stack; moved by the --set-profile plan
  services       canonical service/sockets map for init migration
  repos          expected repo names + `provision:` keyring/mirrorlist
                 packages (checked by the --set-profile plan)

Selection: emerge --set-profile <name-or-index>, eselect profile set,
see --list-profiles. Switching to a profile with another INIT= builds a
Plan+Yes migration table (old stack out, new stack in, services/sockets
moved, repos/keys/mirrorlists flagged); a profile without INIT= (custom)
switches with a plain symlink swap.
Leaf name patterns: <init>/{base,server}; <init>/desktop; <init>/desktop/wm/<wm>[/<gpu>] (+ desktop/wm/niri/noctalia[/<gpu>]); <init>/desktop/de/<de>[/<gpu>]; custom/base
