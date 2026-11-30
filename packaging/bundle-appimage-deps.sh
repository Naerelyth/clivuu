#!/usr/bin/env bash
set -euo pipefail

# Bundle non-system GTK4, Libadwaita, gtk4-layer-shell, and GStreamer runtime
# dependencies into an AppImage staging tree using relative ELF RUNPATHs so
# host subprocesses (ffmpeg, curl, lp, gio) never inherit LD_LIBRARY_PATH.

if [[ $# -lt 1 ]]; then
  echo "Usage: $0 <appdir> [extra_lib_dirs_colon_separated]" >&2
  exit 2
fi

appdir="$1"
extra_lib_dirs="${2:-}"
usr_dir="${appdir}/usr"
desktop_bin="${usr_dir}/libexec/clivuu-desktop"
lib_dir="${usr_dir}/lib"
gst_dir="${lib_dir}/gstreamer-1.0"
gst_libexec="${usr_dir}/libexec/gstreamer-1.0"
pixbuf_dir="${lib_dir}/gdk-pixbuf-2.0"
im_dir="${lib_dir}/gtk-4.0/4.0.0/immodules"
gio_dir="${lib_dir}/gio/modules"
schema_dir="${usr_dir}/share/glib-2.0/schemas"
icon_dir="${usr_dir}/share/icons"

if [[ ! -f "$desktop_bin" ]]; then
  echo "bundle-appimage-deps: missing desktop binary: $desktop_bin" >&2
  exit 1
fi

if ! command -v patchelf >/dev/null 2>&1; then
  echo "bundle-appimage-deps: 'patchelf' is required to bundle AppImage dependencies" >&2
  exit 1
fi

# Official AppImage excludelist boundary: host kernel/glibc/GPU/display/IPC/
# PipeWire-daemon/fontconfig libraries stay on the host system.
is_excluded() {
  case "$1" in
    linux-vdso* | ld-linux* | \
    libc.so.* | libm.so.* | libdl.so.* | librt.so.* | libpthread.so.* | \
    libresolv.so.* | libanl.so.* | libutil.so.* | libcrypt.so.* | libnsl.so.* | \
    libnss_*.so.* | libmvec.so.* | \
    libgcc_s.so.* | libstdc++.so.* | \
    libGL.so.* | libGLX.so.* | libEGL.so.* | libGLdispatch.so.* | \
    libGLESv2.so.* | libGLESv1_CM.so.* | libOpenGL.so.* | libvulkan.so.* | \
    libdrm.so.* | libdrm_*.so.* | libgbm.so.* | libglapi.so.* | \
    libX11.so.* | libX11-xcb.so.* | libxcb.so.* | libxcb-*.so.* | \
    libXext.so.* | libXfixes.so.* | libXrender.so.* | libXdamage.so.* | \
    libXcursor.so.* | libXi.so.* | libXrandr.so.* | libXinerama.so.* | \
    libXau.so.* | libXdmcp.so.* | libXcomposite.so.* | libXtst.so.* | \
    libICE.so.* | libSM.so.* | \
    libwayland-client.so.* | libwayland-cursor.so.* | libwayland-egl.so.* | \
    libwayland-server.so.* | libxkbcommon.so.* | \
    libfontconfig.so.* | libfreetype.so.* | \
    libasound.so.* | libpipewire-0.3.so.* | libjack.so.* | \
    libdbus-1.so.* | libsystemd.so.* | libudev.so.* | libselinux.so.* | \
    libseccomp.so.* | libmount.so.* | libblkid.so.* | libuuid.so.* | \
    libz.so.* | libexpat.so.* | libcups.so.* | \
    libgmp.so.* | libgpg-error.so.* | libgcrypt.so.* | libgnutls.so.* | \
    libp11-kit.so.* | libssl.so.* | libcrypto.so.* | \
    libkrb5.so.* | libk5crypto.so.* | libcom_err.so.* | libkrb5support.so.* | \
    libgssapi_krb5.so.* | libkeyutils.so.* | \
    libcap.so.* | libattr.so.* | libacl.so.* | libaudit.so.* | libpam.so.* | \
    libnettle.so.* | libhogweed.so.* | libtasn1.so.*)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

arch_triplet() {
  case "$(uname -m)" in
    x86_64) echo "x86_64-linux-gnu" ;;
    aarch64) echo "aarch64-linux-gnu" ;;
    *) echo "" ;;
  esac
}

triplet="$(arch_triplet)"
mkdir -p "$lib_dir" "$gio_dir"

copy_shared_lib() {
  local src="$1"
  local soname="$2"
  local dst="${lib_dir}/${soname}"
  if [[ -f "$dst" ]]; then
    return 1
  fi
  cp -L "$src" "$dst"
  chmod 0755 "$dst"
  return 0
}

find_in_dirs() {
  local target="$1"
  shift
  local dir
  for dir in "$@"; do
    [[ -n "$dir" ]] || continue
    if [[ -e "${dir}/${target}" ]]; then
      echo "${dir}/${target}"
      return 0
    fi
  done
  return 1
}

# 1. Stage dynamically loaded libgtk4-layer-shell.so.0 (needed on KDE/niri/Hyprland).
layer_search=()
if [[ -n "$extra_lib_dirs" ]]; then
  IFS=':' read -r -a extra_arr <<< "$extra_lib_dirs"
  layer_search+=("${extra_arr[@]}")
fi
[[ -n "$triplet" ]] && layer_search+=("/usr/lib/${triplet}" "/usr/local/lib/${triplet}")
layer_search+=("/usr/lib64" "/usr/lib" "/usr/local/lib64" "/usr/local/lib")

if layer_src="$(find_in_dirs "libgtk4-layer-shell.so.0" "${layer_search[@]}")"; then
  copy_shared_lib "$layer_src" "libgtk4-layer-shell.so.0" || true
  echo "bundle-appimage-deps: bundled libgtk4-layer-shell.so.0 from ${layer_src}"
else
  echo "bundle-appimage-deps: note: libgtk4-layer-shell.so.0 not found; skipping" >&2
fi

# 2. Stage required GStreamer runtime plugins and gst-plugin-scanner.
gst_candidates=()
[[ -n "$triplet" ]] && gst_candidates+=("/usr/lib/${triplet}/gstreamer-1.0")
gst_candidates+=("/usr/lib64/gstreamer-1.0" "/usr/lib/gstreamer-1.0")
if command -v pkg-config >/dev/null 2>&1; then
  pkg_gst="$(PKG_CONFIG_SYSROOT_DIR="" pkg-config --variable=pluginsdir gstreamer-1.0 2>/dev/null || true)"
  [[ -n "$pkg_gst" ]] && gst_candidates+=("$pkg_gst")
fi

host_gst_dir=""
for d in "${gst_candidates[@]}"; do
  if [[ -f "${d}/libgstcoreelements.so" ]]; then
    host_gst_dir="$d"
    break
  fi
done

if [[ -n "$host_gst_dir" ]]; then
  mkdir -p "$gst_dir"
  gst_plugins=(
    libgstcoreelements.so
    libgstapp.so
    libgstvideoconvertscale.so
    libgstvideorate.so
    libgstvideocrop.so
    libgstvpx.so
    libgstmatroska.so
    libgstflac.so
    libgstaudioparsers.so
    libgstpulseaudio.so
    libgstaudiomixer.so
    libgstaudioconvert.so
    libgstaudioresample.so
    libgstvolume.so
    libgstaudiofx.so
    libgstautodetect.so
    libgstpipewire.so
    libgsttypefindfunctions.so
    libgstplayback.so
  )
  copied_gst=0
  for plugin in "${gst_plugins[@]}"; do
    if [[ -f "${host_gst_dir}/${plugin}" ]]; then
      cp -L "${host_gst_dir}/${plugin}" "${gst_dir}/${plugin}"
      chmod 0755 "${gst_dir}/${plugin}"
      copied_gst=$((copied_gst + 1))
    fi
  done
  echo "bundle-appimage-deps: bundled ${copied_gst} GStreamer plugins from ${host_gst_dir}"

  scanner_candidates=()
  [[ -n "$triplet" ]] && scanner_candidates+=(
    "/usr/lib/${triplet}/gstreamer1.0/gstreamer-1.0/gst-plugin-scanner"
    "/usr/libexec/gstreamer-1.0/gst-plugin-scanner"
  )
  scanner_candidates+=(
    "/usr/libexec/gstreamer-1.0/gst-plugin-scanner"
    "/usr/lib/gstreamer-1.0/gst-plugin-scanner"
  )
  for scanner in "${scanner_candidates[@]}"; do
    if [[ -x "$scanner" ]]; then
      mkdir -p "$gst_libexec"
      cp -L "$scanner" "${gst_libexec}/gst-plugin-scanner"
      chmod 0755 "${gst_libexec}/gst-plugin-scanner"
      break
    fi
  done
else
  echo "bundle-appimage-deps: note: host GStreamer plugins directory not found" >&2
fi

# 3. Stage gdk-pixbuf loaders when present on the build host (e.g. Ubuntu/Debian).
pixbuf_candidates=()
[[ -n "$triplet" ]] && pixbuf_candidates+=("/usr/lib/${triplet}/gdk-pixbuf-2.0/2.10.0/loaders")
pixbuf_candidates+=("/usr/lib64/gdk-pixbuf-2.0/2.10.0/loaders" "/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders")
host_pixbuf_dir=""
for d in "${pixbuf_candidates[@]}"; do
  if [[ -d "$d" ]] && find "$d" -maxdepth 1 -name '*.so' -print -quit | grep -q .; then
    host_pixbuf_dir="$d"
    break
  fi
done

if [[ -n "$host_pixbuf_dir" ]]; then
  mkdir -p "${pixbuf_dir}/loaders"
  for loader in "${host_pixbuf_dir}"/*.so; do
    [[ -f "$loader" ]] || continue
    cp -L "$loader" "${pixbuf_dir}/loaders/$(basename "$loader")"
    chmod 0755 "${pixbuf_dir}/loaders/$(basename "$loader")"
  done
  echo "bundle-appimage-deps: bundled gdk-pixbuf loaders from ${host_pixbuf_dir}"
fi

# 4. Stage GTK4 IBus IM module when available so CJK input works on XWayland/X11.
im_candidates=()
[[ -n "$triplet" ]] && im_candidates+=("/usr/lib/${triplet}/gtk-4.0/4.0.0/immodules/libim-ibus.so")
im_candidates+=("/usr/lib64/gtk-4.0/4.0.0/immodules/libim-ibus.so" "/usr/lib/gtk-4.0/4.0.0/immodules/libim-ibus.so")
for im in "${im_candidates[@]}"; do
  if [[ -f "$im" ]]; then
    mkdir -p "$im_dir"
    cp -L "$im" "${im_dir}/libim-ibus.so"
    chmod 0755 "${im_dir}/libim-ibus.so"
    break
  fi
done

# 5. Stage compiled GTK4 GSettings schemas and Adwaita symbolic icons.
host_schema_dir="/usr/share/glib-2.0/schemas"
if [[ -d "$host_schema_dir" ]] && command -v glib-compile-schemas >/dev/null 2>&1; then
  mkdir -p "$schema_dir"
  copied_schemas=0
  for pattern in \
    "org.gtk.gtk4.Settings.*.gschema.xml" \
    "org.gtk.Settings.*.gschema.xml" \
    "org.gnome.desktop.interface.gschema.xml" \
    "org.gnome.desktop.enums.xml"; do
    for f in ${host_schema_dir}/${pattern}; do
      if [[ -f "$f" ]]; then
        cp -L "$f" "${schema_dir}/"
        copied_schemas=$((copied_schemas + 1))
      fi
    done
  done
  if [[ "$copied_schemas" -gt 0 ]]; then
    glib-compile-schemas "$schema_dir"
    echo "bundle-appimage-deps: compiled ${copied_schemas} GSettings schemas"
  else
    rmdir "$schema_dir" 2>/dev/null || true
  fi
fi

if [[ -f "/usr/share/icons/hicolor/index.theme" && ! -f "${icon_dir}/hicolor/index.theme" ]]; then
  mkdir -p "${icon_dir}/hicolor"
  cp -L "/usr/share/icons/hicolor/index.theme" "${icon_dir}/hicolor/index.theme"
fi

if [[ -d "/usr/share/icons/Adwaita/symbolic" ]]; then
  mkdir -p "${icon_dir}/Adwaita"
  [[ -f "/usr/share/icons/Adwaita/index.theme" ]] && \
    cp -L "/usr/share/icons/Adwaita/index.theme" "${icon_dir}/Adwaita/index.theme"
  cp -a "/usr/share/icons/Adwaita/symbolic" "${icon_dir}/Adwaita/symbolic"
  if [[ -d "/usr/share/icons/Adwaita/symbolic-up-to-32" ]]; then
    cp -a "/usr/share/icons/Adwaita/symbolic-up-to-32" "${icon_dir}/Adwaita/symbolic-up-to-32"
  fi
  find "${icon_dir}/Adwaita" -xtype l -delete
  if command -v gtk4-update-icon-cache >/dev/null 2>&1; then
    gtk4-update-icon-cache -q -t -f "${icon_dir}/Adwaita" || true
  fi
  echo "bundle-appimage-deps: bundled Adwaita symbolic icons"
fi

# 6. Compute recursive ELF dependency closure for clivuu-desktop and all plugins.
scan_ld_path="${lib_dir}"
if [[ -n "$extra_lib_dirs" ]]; then
  scan_ld_path="${extra_lib_dirs}:${scan_ld_path}"
fi

while true; do
  added=0
  targets=("$desktop_bin")
  for f in "${lib_dir}"/*.so* "${gst_dir}"/*.so "${pixbuf_dir}/loaders"/*.so "${im_dir}"/*.so "${gst_libexec}/gst-plugin-scanner"; do
    [[ -f "$f" ]] && targets+=("$f")
  done

  while IFS=$'\t' read -r soname resolved; do
    [[ -n "$soname" && -n "$resolved" ]] || continue
    if is_excluded "$soname"; then
      continue
    fi
    if [[ ! -f "$resolved" ]]; then
      echo "bundle-appimage-deps: unresolved shared library: ${soname} (${resolved})" >&2
      exit 1
    fi
    if copy_shared_lib "$resolved" "$soname"; then
      added=$((added + 1))
    fi
  done < <(
    LD_LIBRARY_PATH="$scan_ld_path" ldd "${targets[@]}" 2>/dev/null | awk '
      /=>/ {
        soname = $1
        path = $3
        if (path ~ /^\//) {
          print soname "\t" path
        }
      }
    ' | sort -u
  )

  [[ "$added" -eq 0 ]] && break
done

bundled_count="$(find "$lib_dir" -maxdepth 1 -type f -name '*.so*' | wc -l)"
echo "bundle-appimage-deps: staged ${bundled_count} shared libraries in usr/lib"

# 7. Patch relative RUNPATHs so bundled ELF objects resolve via $ORIGIN without
#    polluting LD_LIBRARY_PATH for external host tools.
chmod u+w "$desktop_bin"
patchelf --set-rpath '$ORIGIN/../lib' "$desktop_bin"

for f in "${lib_dir}"/*.so*; do
  [[ -f "$f" ]] || continue
  chmod u+w "$f"
  patchelf --set-rpath '$ORIGIN' "$f"
done

if [[ -d "$gst_dir" ]]; then
  for f in "${gst_dir}"/*.so; do
    [[ -f "$f" ]] || continue
    chmod u+w "$f"
    patchelf --set-rpath '$ORIGIN/..' "$f"
  done
fi

if [[ -x "${gst_libexec}/gst-plugin-scanner" ]]; then
  chmod u+w "${gst_libexec}/gst-plugin-scanner"
  patchelf --set-rpath '$ORIGIN/../../lib' "${gst_libexec}/gst-plugin-scanner"
fi

if [[ -d "${pixbuf_dir}/loaders" ]]; then
  for f in "${pixbuf_dir}/loaders"/*.so; do
    [[ -f "$f" ]] || continue
    chmod u+w "$f"
    patchelf --set-rpath '$ORIGIN/../..' "$f"
  done
fi

if [[ -d "$im_dir" ]]; then
  for f in "${im_dir}"/*.so; do
    [[ -f "$f" ]] || continue
    chmod u+w "$f"
    patchelf --set-rpath '$ORIGIN/../../..' "$f"
  done
fi

# 8. Generate relocatable gdk-pixbuf loaders.cache.in template (instantiated by AppRun).
if [[ -d "${pixbuf_dir}/loaders" ]]; then
  query_bin=""
  for cand in \
    "$(command -v gdk-pixbuf-query-loaders 2>/dev/null || true)" \
    "$(command -v gdk-pixbuf-query-loaders-64 2>/dev/null || true)" \
    "/usr/lib/${triplet}/gdk-pixbuf-2.0/gdk-pixbuf-query-loaders" \
    "/usr/lib64/gdk-pixbuf-2.0/gdk-pixbuf-query-loaders"; do
    if [[ -n "$cand" && -x "$cand" ]]; then
      query_bin="$cand"
      break
    fi
  done
  if [[ -n "$query_bin" ]]; then
    LD_LIBRARY_PATH="$lib_dir" "$query_bin" "${pixbuf_dir}/loaders"/*.so \
      | sed "s|${pixbuf_dir}/loaders/|__CLIVUU_APPDIR__/lib/gdk-pixbuf-2.0/loaders/|g" \
      > "${pixbuf_dir}/loaders.cache.in"
    echo "bundle-appimage-deps: generated relocatable gdk-pixbuf loaders.cache.in"
  fi
fi

# 9. Verify clivuu-desktop and bundled plugins have zero missing dynamic libraries after patching.
verify_targets=("$desktop_bin")
for f in "${gst_dir}"/*.so "${pixbuf_dir}/loaders"/*.so "${im_dir}"/*.so "${gst_libexec}/gst-plugin-scanner"; do
  [[ -f "$f" ]] && verify_targets+=("$f")
done
if ldd "${verify_targets[@]}" | grep -F "not found" >&2; then
  echo "bundle-appimage-deps: unresolved dynamic libraries remain in bundled AppImage" >&2
  exit 1
fi
