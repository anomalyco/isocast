#!/bin/sh
# On Fedora: dnf builddep packaging/rpm/isocast.spec, then run this from
# the repository root. Package the committed tree (not uncommitted edits).
set -eu
version=$(git show HEAD:Cargo.toml | sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p')
test -n "$version"
mkdir -p dist
out=$(cd dist && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/SOURCES"
git show HEAD:packaging/rpm/isocast.spec | sed "s/^Version:.*/Version:        $version/" > "$work/isocast.spec"
# Keep the source RPM self-contained: only the selected prebuilt files go
# into Source1. The stock spec and source tarball stay unchanged by default.
scripts/package-linux.sh --stage-blood "$work/blood/bin" "$work/blood/share/isocast/fonts"
if [ -d "$work/blood" ]; then
  tar -C "$work/blood" -czf "$work/SOURCES/blood.tar.gz" .
  # Build and install only the Rust binaries not supplied in Source1.
  pkgs=''
  bins=''
  if [ ! -f "$work/blood/bin/isocast-media" ]; then
    pkgs="$pkgs -p isocast-media"
    bins="$bins isocast-media"
  fi
  if [ ! -f "$work/blood/bin/isocast-browser" ]; then
    pkgs="$pkgs -p isocast-browser"
    bins="$bins isocast-browser"
  fi
  if [ ! -f "$work/blood/bin/isocast-vst3" ]; then
    pkgs="$pkgs -p isocast-vst3"
    bins="$bins isocast-vst3"
  fi
  if [ ! -f "$work/blood/bin/isocast-vst2" ]; then
    bins="$bins isocast-vst2"
  fi
  if [ ! -f "$work/blood/bin/isocast" ]; then
    pkgs="$pkgs -p isocast-cli"
    bins="$bins isocast"
  fi
  if [ ! -f "$work/blood/bin/isocastd" ]; then
    pkgs="$pkgs -p isocast-daemon"
    bins="$bins isocastd"
  fi
  if [ ! -f "$work/blood/bin/isocast-ui" ]; then pkgs="$pkgs -p \"\$app_target\""; fi
  pkgs=${pkgs# }
  bins=${bins# }
  # RPM resolves the dlopen libraries by their 64-bit SONAME provides.
  awk -v pkgs="$pkgs" -v bins="$bins" -v engine="${ISOCAST_ENGINE_TARGET:-isocastd}" \
      -v ui="${ISOCAST_APP_TARGET:-isocast-rune}" '
    /^Source0:/ {
      print
      print "Source1:        blood.tar.gz"
      if (engine == "isocastd-blood") print "Recommends:     libvo-aacenc.so.0()(64bit) libopus.so.0()(64bit)"
      next
    }
    /^cargo build / {
      if (pkgs != "") print "cargo build --locked --release " pkgs
      else print ": # all binaries supplied in Source1"
      next
    }
    /^install -Dm755 -t / {
      print "mkdir -p %{buildroot}%{_prefix}"
      print "tar -xzf %{SOURCE1} -C %{buildroot}%{_prefix}"
      if (bins != "") {
        print "for exe in " bins "; do"
        print "  install -Dm755 -t %{buildroot}%{_bindir} \"${CARGO_TARGET_DIR:-target}/release/$exe\""
        print "done"
      }
      next
    }
    /^install -Dm755 .*app_target/ && ui == "isocast-ui-blood" { next }
    { print }
  ' "$work/isocast.spec" > "$work/blood.spec"
  if [ -d "$work/blood/share/isocast" ]; then echo '%{_datadir}/isocast' >> "$work/blood.spec"; fi
  if [ "${ISOCAST_BLOOD_BUNDLE-0}" = 1 ]; then
    printf '%s\n' '%{_bindir}/isocast-log-relay' '%{_bindir}/isocast-mcp' '%{_bindir}/isocast-run' >> "$work/blood.spec"
  fi
  mv "$work/blood.spec" "$work/isocast.spec"
fi
git archive --format=tar.gz --prefix="isocast-$version/" -o "$work/SOURCES/isocast-$version.tar.gz" HEAD
rpmbuild -ba --define "_topdir $work" --define "_srcrpmdir $out" --define "_rpmdir $out" "$work/isocast.spec"
