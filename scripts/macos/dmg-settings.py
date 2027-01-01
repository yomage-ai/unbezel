"""Finder layout for dmgbuild, executed from the repository root."""

import os
import subprocess

format = "UDZO"
compression_level = 9
# Leave the signed bundle untouched. SetFile -a E adds a FinderInfo xattr.
files = [defines["app"]]
# Finder displays the symlink's own name. Match the artwork even on English systems.
destination = "应用程序"
symlinks = {destination: "/Applications"}
icon = "assets/brand/desktop/unbezel.icns"
background = defines["background"]

window_rect = ((160, 150), (640, 360))
show_toolbar = show_sidebar = show_status_bar = show_pathbar = False
icon_size = 96
text_size = 13
icon_locations = {"Unbezel.app": (168, 168), destination: (472, 168)}


def create_hook(mount_point, options):
    # dmgbuild uses ditto without checking its exit status. Reject a partial copy.
    app = os.path.join(mount_point, "Unbezel.app")
    subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", app], check=True)
