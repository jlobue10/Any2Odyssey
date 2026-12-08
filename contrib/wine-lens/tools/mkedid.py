#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Write the .reg file that gives Wine's monitor entries their real EDIDs.

Wine (under XWayland) leaves every monitor as "Default_Monitor" with no EDID. This pairs each Wine monitor
slot with the physical monitor at the same place on the desktop (monprobe.exe output against xrandr), then
writes, per slot: the EDID on the Default_Monitor entry, a DISPLAY\\<MODEL>\\000N&0000 entry with a monitor
interface, and Linked=0 on the Default_Monitor interface.

It also notes where the Odyssey 3D is on Wine's desktop ("x y width height" in <odyssey file>, empty when it
is not connected), for the program that shows pictures through Leia's weaver.

usage: mkedid.py <monprobe output file> <out.reg> [<odyssey file>]
       mkedid.py --place <odyssey file>      only note where the Odyssey 3D is now
"""
import glob, re, subprocess, sys

IFACE = "{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
ENUM = r"HKEY_LOCAL_MACHINE\System\CurrentControlSet\Enum\DISPLAY"
CLASSES = r"HKEY_LOCAL_MACHINE\System\CurrentControlSet\Control\DeviceClasses" + "\\" + IFACE
HIDING_CLASS = ("System", "{4d36e97d-e325-11ce-bfc1-08002be10318}")   # see where it is used
SLOTS = 16                        # monitor slots cleared for every model at each start, at the least

def xrandr_monitors():
    out = subprocess.run(["xrandr", "--listmonitors"], capture_output=True, text=True).stdout
    mons, origin = [], (0, 0)
    for m in re.finditer(r"\+(\*?)(\S+) (\d+)/\d+x(\d+)/\d+\+(\d+)\+(\d+)", out):
        primary, name, w, h, x, y = m.group(1), m.group(2), *map(int, m.groups()[2:])
        mons.append((name, w, h, x, y))
        if primary: origin = (x, y)
    return [(n, w, h, x - origin[0], y - origin[1]) for n, w, h, x, y in mons]

def wine_monitors(path):
    res = []
    for m in re.finditer(r"DISPLAY(\d+) (\d+)x(\d+) at (-?\d+),(-?\d+)", open(path).read()):
        n, w, h, x, y = map(int, m.groups())
        res.append((n - 1, w, h, x, y))
    return res

def edid_of(connector):
    # Two graphics cards can both have a connector of this name; the monitor is on the one with an EDID.
    for path in sorted(glob.glob(f"/sys/class/drm/card*-{connector}/edid")):
        edid = open(path, "rb").read()[:256]
        if len(edid) >= 128: return edid
    return bytes(128)

def model_of(edid):
    v = (edid[8] << 8) | edid[9]
    # Three letters of five bits each, 1 to 26 for A to Z. The model goes into registry key names and
    # strings: the values past Z, which a malformed EDID can hold, would put "[", "\" or "]" there.
    pnp = "".join(chr(64 + n) if n <= 26 else "_" for n in ((v >> s) & 31 for s in (10, 5, 0)))
    return "%s%02X%02X" % (pnp, edid[11], edid[10])

def name_of(edid):
    """The monitor's name from its EDID (the 0xFC descriptor)."""
    for i in range(54, 126, 18):
        if edid[i:i + 3] == b"\0\0\0" and edid[i + 3] == 0xFC:
            return edid[i + 5:i + 18].split(b"\n")[0].decode("ascii", "replace").strip()
    return ""

def is_odyssey_3d(edid): return "G90XF" in name_of(edid)

def hexlist(b): return ",".join("%02x" % c for c in b)

def note_place(real, odyssey):
    places = ["%d %d %d %d" % (x, y, w, h) for name, w, h, x, y in real if is_odyssey_3d(edid_of(name))]
    open(odyssey, "w").write(places[0] + "\n" if len(places) == 1 else "")

def preference(monitor):
    """Among mirrored monitors, which are at the same place: the Odyssey 3D, then one with an EDID, then by name."""
    edid = edid_of(monitor[0])
    return (not is_odyssey_3d(edid), not any(edid), monitor[0])

def named_before(out):
    """The monitor entries the registry file of the start before this one names, written or deleted there:
    {model: {slots}}. Only names that model_of() can give are taken from it."""
    try: text = open(out, errors="replace").read()
    except OSError: return {}
    found = {}
    for model, slot in re.findall(r"^\[-?" + re.escape(ENUM) + r"\\([@A-Z_]{3}[0-9A-F]{4})\\(\d{4})&0000\]\r?$", text, re.M):
        if int(slot) < 4 * SLOTS: found.setdefault(model, set()).add(int(slot))
    return found

def main(probe, out, odyssey=None):
    real = xrandr_monitors()
    if odyssey: note_place(real, odyssey)
    pairs = []
    for slot, w, h, x, y in wine_monitors(probe):
        match = [r for r in real if r[1:] == (w, h, x, y) and r[0] not in [p[1] for p in pairs]]
        if not match: sys.exit(f"slot {slot}: no monitor at {w}x{h}+{x}+{y}")
        name = min(match, key=preference)[0]
        pairs.append((slot, name, edid_of(name)))
    # Wine sometimes reports the primary monitor without a usable name; one slot left over can only be it.
    # Mirrored monitors share a place and, when Wine shows them as one, a slot: the others need none.
    placed = {r[1:] for r in real if r[0] in [p[1] for p in pairs]}
    left = [r for r in real if r[1:] not in placed]
    free = [s for s in range(len({r[1:] for r in real})) if s not in [p[0] for p in pairs]]
    if len({r[1:] for r in left}) == 1 and len(free) == 1:
        name = min(left, key=preference)[0]
        pairs.append((free[0], name, edid_of(name)))
    pairs.sort()
    # Forget the pairings of an earlier layout. Only the slots of the monitors connected now used to be
    # deleted, for the models connected now: with three monitors at one start and two at a later one, or a
    # monitor unplugged, the entry of the one that had gone stayed in the prefix for good (Wine's own scan
    # ignores these entries, so Wine does not remove them either), and Leia's service was shown a monitor
    # that is not there. Now every model this file named at the start before is deleted too (it is read
    # before it is written anew, and its deletions are carried along in case Wine did not import it), in
    # every slot named and in a fixed number of slots at the least.
    before = named_before(out)
    models = {model_of(e) for _, _, e in pairs} | set(before)
    slots = max([SLOTS, len(real)] + [1 + slot for named in before.values() for slot in named])
    # (the class the entries below are filed under has a key of its own, as every class a device names must)
    lines = ["REGEDIT4", "", r"[HKEY_LOCAL_MACHINE\System\CurrentControlSet\Control\Class" + "\\" + HIDING_CLASS[1] + "]", ""]
    for slot in range(slots):
        for model in sorted(models):
            inst = "%04d&0000" % slot
            lines += [f"[-{ENUM}\\{model}\\{inst}]", f"[-{CLASSES}\\##?#DISPLAY#{model}#{inst}#{IFACE}]", ""]
    for slot, name, edid in pairs:
        model, inst = model_of(edid), "%04d&0000" % slot
        link = f"##?#DISPLAY#{model}#{inst}#{IFACE}"
        hwid = hexlist(("MONITOR\\" + model).encode() + b"\0\0")
        lines += [
            f"[{ENUM}\\Default_Monitor\\{inst}\\Device Parameters]", '"BAD_EDID"=-', f'"EDID"=hex:{hexlist(edid)}', "",
            f"[{CLASSES}\\##?#DISPLAY#Default_Monitor#{inst}#{IFACE}\\#\\Control]", '"Linked"=dword:00000000', "",
            # Not in the monitor class, on purpose: Wine's own monitor scan must not pick these entries up, or
            # it counts every monitor twice and hands out the primary one with a null handle, at which Leia's
            # session gives up on the whole list. Up to Wine 11.22 the scan compared the class as written, and
            # the monitor class in lowercase was enough to hide them. Wine 11.23 compares it without regard to
            # case, and its SetupDi lists no interface of a device that has no class at all: so they are filed
            # under the system class, which Leia's code never looks at (it finds them by their interface).
            f"[{ENUM}\\{model}\\{inst}]", f'"Class"="{HIDING_CLASS[0]}"',
            f'"ClassGUID"="{HIDING_CLASS[1]}"', '"DeviceDesc"="Generic PnP Monitor"',
            '"Driver"="{4D36E96E-E325-11CE-BFC1-08002BE10318}\\\\%04d"' % (10 + slot), f'"HardwareID"=hex(7):{hwid}', "",
            f"[{ENUM}\\{model}\\{inst}\\Device Parameters]", f'"EDID"=hex:{hexlist(edid)}', "",
            f"[{CLASSES}\\{link}]", f'"DeviceInstance"="DISPLAY\\\\{model}\\\\{inst}"', "",
            f"[{CLASSES}\\{link}\\#]", f'"SymbolicLink"="\\\\\\\\?\\\\DISPLAY#{model}#{inst}#{IFACE}"', "",
            f"[{CLASSES}\\{link}\\#\\Control]", '"Linked"=dword:00000001', "",
        ]
        print(f"slot {slot}: {name} {model}", file=sys.stderr)
    open(out, "w").write("\r\n".join(lines))

if sys.argv[1:2] == ["--place"]: note_place(xrandr_monitors(), sys.argv[2])
else: main(*sys.argv[1:4])
