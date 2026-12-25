# Shell functions the recipes of the PHP layers share: Debian's packages, unpacked and not
# installed, so the layers hold no dpkg state. Every such recipe has a copy of this file, and
# crates/potter/tests/catalog_agreement.rs fails when two copies differ.
#
# A recipe sets `layer`, its name, before it reads this file.
#
# PHP's snapshot date is its own: PHP's fixes come monthly, and os-min's libraries satisfy a newer
# PHP of the same Debian release.
snapshot=20261224T000000Z
triplet="$(uname -m)-linux-gnu"
api=20240924
debs=/tmp/debs
# Where libraries go: on the dynamic linker's default path, and not the directory Debian's own
# packages use, so that a layer never holds a file of os-full, build-tools or an `apt` step.
libdir=/usr/lib
# The libraries of os-min, which every image has.
os_min="libc.so.6 libm.so.6 libdl.so.2 libpthread.so.0 librt.so.1 libresolv.so.2 libgcc_s.so.1
libstdc++.so.6 libatomic.so.1 libcrypt.so.1 libssl.so.3 libcrypto.so.3 libzstd.so.1 libz.so.1
libffi.so.8 libyaml-0.so.2 libgmp.so.10 libreadline.so.8 libtinfo.so.6 libncursesw.so.6
libsqlite3.so.0 libbz2.so.1.0 liblzma.so.5"

# fetch PACKAGE...: unpacks the packages, and the dependencies the root lacks, each under
# $debs/<package>.
fetch() {
  mkdir -p "$debs/apt/lists/partial" "$debs/apt/cache/archives/partial" "$debs/apt/sources"
  for suite in "debian trixie trixie-updates" "debian-security trixie-security"; do
    printf 'Types: deb\nURIs: %s\nSuites: %s\nComponents: main\nSigned-By: %s\n\n' \
      "http://snapshot.debian.org/archive/${suite%% *}/$snapshot/" "${suite#* }" \
      /usr/share/keyrings/debian-archive-keyring.gpg
  done > "$debs/apt/sources/snapshot.sources"
  printf '%s\n' 'APT::Sandbox::User "root";' 'Acquire::Check-Valid-Until "false";' \
    'Acquire::Retries "3";' 'Debug::NoLocking "1";' "Dir::Etc::SourceList \"/dev/null\";" \
    "Dir::Etc::SourceParts \"$debs/apt/sources\";" "Dir::State::Lists \"$debs/apt/lists\";" \
    "Dir::Cache \"$debs/apt/cache\";" 'Dir::Log "/dev/null";' > "$debs/apt/apt.conf"
  APT_CONFIG="$debs/apt/apt.conf" apt-get update
  APT_CONFIG="$debs/apt/apt.conf" apt-get install -y --download-only --no-install-recommends "$@"
  for deb in "$debs"/apt/cache/archives/*.deb; do
    dpkg-deb -x "$deb" "$debs/$(dpkg-deb -f "$deb" Package)"
  done
}

# version PACKAGE VERSION: fails unless the package's upstream version is VERSION.
version() {
  got="$(dpkg-deb -f "$debs"/apt/cache/archives/"$1"_*.deb Version | sed 's/^[0-9]*://; s/[-+].*//')"
  test "$got" = "$2" || { echo "$1 is $got at $snapshot, not $2" >&2; exit 1; }
}

# put MODE FILE DEST: installs the file, and the copyright file of the package it is from.
put() {
  install -D -m "$1" "$2" "$3"
  case "$2" in
    "$debs"/*) package="${2#"$debs"/}"; package="${package%%/*}"; doc="$debs/$package/usr/share/doc" ;;
    *) package="$(dpkg -S "$2" | sed 's/:.*//; s/,.*//')"; doc=/usr/share/doc ;;
  esac
  # A package may leave its documentation to one it depends on.
  if test -L "$doc/$package"; then
    package="$(readlink "$doc/$package")"
    for doc in "$doc" "$debs/$package/usr/share/doc" /usr/share/doc; do
      test ! -e "$doc/$package/copyright" || break
    done
  fi
  test -e "/usr/share/doc/potter/$layer/$package" ||
    install -D -m 644 "$doc/$package/copyright" "/usr/share/doc/potter/$layer/$package"
}

# libraries DIR FILE...: puts into DIR what the files link against, unless os-min or $libdir has it.
libraries() {
  dir="$1"
  shift
  path="$(find "$debs" -type d -path "*/usr/lib/$triplet*" | tr '\n' ':')$libdir"
  LD_LIBRARY_PATH="$path" ldd "$@" > "$debs/ldd"
  if grep 'not found' "$debs/ldd"; then exit 1; fi
  awk '$2 == "=>" { print $1, $3 }' "$debs/ldd" | sort -u > "$debs/needed"
  while read -r name file; do
    case " $(echo $os_min) " in *" $name "*) continue ;; esac
    test -e "$dir/$name" || put 644 "$(realpath "$file")" "$dir/$name"
  done < "$debs/needed"
}

# extensions: every PHP extension in the packages that the root does not have, switched on for the
# command line and php-fpm.
extensions() {
  new=
  for so in "$debs"/*/usr/lib/php/$api/*.so; do
    name="$(basename "$so" .so)"
    test ! -e "/usr/lib/php/$api/$name.so" || continue
    put 644 "$so" "/usr/lib/php/$api/$name.so"
    ini="$(find "$debs" -path "*/usr/share/php8.4-*/$name.ini" -o -path "*/mods-available/$name.ini")"
    put 644 "$ini" "/etc/php/8.4/mods-available/$name.ini"
    priority="$(sed -n 's/^; *priority=//p' "$ini")"
    mkdir -p /etc/php/8.4/cli/conf.d
    ln -s "../../mods-available/$name.ini" "/etc/php/8.4/cli/conf.d/${priority:-20}-$name.ini"
    new="$new /usr/lib/php/$api/$name.so"
  done
  test -n "$new"
  libraries "$libdir" $new
}
