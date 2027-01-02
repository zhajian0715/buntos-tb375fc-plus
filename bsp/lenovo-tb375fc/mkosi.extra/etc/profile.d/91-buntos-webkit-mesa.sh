# SPDX-License-Identifier: GPL-3.0-or-later
# WebKitGTK passes library search directories to its sandbox as read-only
# mounts, but not directories referenced only by /etc/ld.so.cache. Expose
# the package root (no libraries at that level), leaving resolution to the
# existing ldconfig policy. Never disable sandboxing or override a renderer.
if [ -r /opt/mesa/lib/libgbm.so.1 ] && [ -r /opt/mesa/lib/gbm/dri_gbm.so ] &&
   [ -r /opt/mesa/lib/libEGL_mesa.so.0 ] && [ "$(/usr/bin/id -u)" -ge 1000 ]; then
    case ":${LD_LIBRARY_PATH-}:" in
        *:/opt/mesa:*|*:/opt/mesa/lib:*) ;;
        *) export LD_LIBRARY_PATH="${LD_LIBRARY_PATH:+$LD_LIBRARY_PATH:}/opt/mesa" ;;
    esac
fi
