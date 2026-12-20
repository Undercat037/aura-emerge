# Maintainer: Undercat037 <deltacatdeveloper@gmail.com>
pkgname=aura-emerge-git
pkgver=0.0.0
pkgrel=1
pkgdesc="A standalone Gentoo-style emerge for Arch Linux - installs from official repos, the AUR, and ABS, scans PKGBUILDs for supply-chain red flags before building, and runs untrusted build steps inside a bwrap sandbox. (git version)"
arch=('x86_64')
url="https://undercat037.github.io/aura-emerge/"
# Github repo: https://github.com/Undercat037/aura-emerge
# Gitlab repo: https://gitlab.com/Undercat037/aura-emerge
license=('GPL-3.0-only')
depends=('git' 'sudo' 'bubblewrap' 'pacman' 'gnupg' 'libalpm.so')
optdepends=('devtools: for --abs support (pkgctl repo clone)'
            'ae-eselect: full eselect (profile, repository, world, cache, db) instead of the profile-only shim')
makedepends=('rust' 'cargo')
options=('!lto')
conflicts=('portage' 'portage-git' 'eselect-git' 'aura-emerge')
provides=('emerge' 'portageq' 'eselect' 'aura-emerge')
install=aura-emerge.install
backup=('etc/portage/world' 'etc/portage/ae-repos.conf' 'etc/portage/repos.conf/99example.conf'
        # custom/ is the user zone: seed files are backup= entries, so a
        # package upgrade never overwrites user edits (new version lands
        # as .pacnew). Files the user adds (e.g. cp of another profile)
        # are not owned by the package at all and stay untouched.
        'var/db/portage/profiles/1.0/custom/base/parent'
        'var/db/portage/profiles/1.0/custom/base/packages'
        'var/db/portage/profiles/1.0/custom/base/make.defaults'
        'var/db/portage/profiles/1.0/custom/base/services')
source=()
sha256sums=()

pkgver() {
  cd "${startdir:-${PWD}}" || return 1
  local ver rev short pkgid

  # path+file:///…/crate#3.0.28-beta
  # path+file:///…/crate#name@3.0.28-beta
  if command -v cargo >/dev/null 2>&1; then
    pkgid=$(cargo pkgid 2>/dev/null) || pkgid=
    if [[ -n $pkgid && $pkgid == *#* ]]; then
      if [[ $pkgid == *#*@* ]]; then
        ver=${pkgid##*@}
      else
        ver=${pkgid##*#}
      fi
      ver=${ver%%[[:space:]]*}
    fi
  fi

  if [[ -z $ver && -f Cargo.toml ]]; then
    ver=$(awk '
      /^\[package\]/ { in_pkg = 1; next }
      /^\[/ { in_pkg = 0 }
      in_pkg && $0 ~ /^[[:space:]]*version[[:space:]]*=/ {
        line = $0
        sub(/^[^=]*=[[:space:]]*/, "", line)
        gsub(/["\047]/, "", line)
        sub(/[[:space:]].*/, "", line)
        sub(/,.*/, "", line)
        print line
        exit
      }
    ' Cargo.toml)
  fi

  ver=${ver//-/_}
  [[ -n $ver ]] || return 1

  if rev=$(git rev-list --count HEAD 2>/dev/null) && short=$(git rev-parse --short HEAD 2>/dev/null); then
    printf '%s.r%s.g%s' "$ver" "$rev" "$short"
  else
    printf '%s' "$ver"
  fi
}

build() {
  cd "$startdir" || return 1
  cargo build --release --locked

  local bin="$PWD/target/release/aura-emerge"
  "$bin" --gen-manpage >man.1
  "$bin" --gen-completions bash >comp.bash
  "$bin" --gen-completions zsh >comp.zsh
  "$bin" --gen-completions fish >comp.fish
  for f in man.1 comp.bash comp.zsh comp.fish; do
    [[ -s $f ]] || {
      error "empty $f - refusing to package it"
      return 1
    }
  done
}

package() {
  cd "$startdir" || return 1

  install -Dm755 target/release/aura-emerge "$pkgdir/usr/bin/emerge"
  install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"

  # docs + example configs
  install -Dm644 README.MD "$pkgdir/usr/share/doc/$pkgname/README.md"
  install -Dm644 RU-README.MD "$pkgdir/usr/share/doc/$pkgname/RU-README.md"
  install -Dm644 UA-README.MD "$pkgdir/usr/share/doc/$pkgname/UA-README.md"
  install -Dm644 misc/make.conf "$pkgdir/usr/share/doc/$pkgname/examples/make.conf"
  install -Dm644 misc/makepkg.conf "$pkgdir/usr/share/doc/$pkgname/examples/makepkg.conf"
  install -Dm644 misc/package.mask "$pkgdir/usr/share/doc/$pkgname/examples/package.mask"
  install -Dm644 misc/repos.conf "$pkgdir/usr/share/doc/$pkgname/examples/repos.conf"

  # local repos (FEATURES="localrepo")
  install -Dm644 misc/ae-repos.conf "$pkgdir/etc/portage/ae-repos.conf"
  # repos.conf (FEATURES="repos")
  install -Dm644 misc/repos.conf "$pkgdir/etc/portage/repos.conf/99example.conf"

  # install manpage
  install -Dm644 man.1 "$pkgdir/usr/share/man/man1/emerge.1"

  # /etc/portage: world is tracked, sets/ and hooks/ are user dirs
  install -dm755 "$pkgdir/etc/portage/sets"
  install -dm755 "$pkgdir/etc/portage/hooks"
  install -Dm644 /dev/null "$pkgdir/etc/portage/world"

  # shell completions
  install -Dm644 comp.bash "$pkgdir/usr/share/bash-completion/completions/emerge"
  install -Dm644 comp.zsh "$pkgdir/usr/share/zsh/site-functions/_emerge"
  install -Dm644 comp.fish "$pkgdir/usr/share/fish/vendor_completions.d/emerge.fish"

  # profile tree (1.0/<init>/{base,desktop,server}, layers/de + layers/gpu
  # components, custom/ user zone) for --list-profiles / --set-profile /
  # eselect profile set, incl. the init migration data (init.packages,
  # services, make.defaults INIT=, repos + provision)
  if [[ -d profiles/1.0 ]]; then
    install -dm755 "$pkgdir/var/db/portage/profiles"
    cp -r profiles/1.0 "$pkgdir/var/db/portage/profiles/"
    install -Dm644 profiles/README.md "$pkgdir/usr/share/doc/$pkgname/profiles-README.md"
  fi

  # eselect shim (profile module only). post_install links it into
  # /usr/local only when no real eselect (aura-emerge-eselect) is installed, so
  # nothing here can conflict with ae-eselect's files.
  install -Dm755 misc/eselect-shim.sh "$pkgdir/usr/lib/aura-emerge/eselect-shim"
  install -Dm644 misc/eselect.bash-completion "$pkgdir/usr/share/aura-emerge/eselect-shim/eselect.bash-completion"
  install -Dm644 misc/_eselect "$pkgdir/usr/share/aura-emerge/eselect-shim/_eselect"
  install -Dm644 misc/eselect.fish "$pkgdir/usr/share/aura-emerge/eselect-shim/eselect.fish"
}
