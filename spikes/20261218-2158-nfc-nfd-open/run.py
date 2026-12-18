import os, tempfile, unicodedata
d = tempfile.mkdtemp(prefix="nfd-")
nfd = unicodedata.normalize("NFD", "caf\u00e9.md"); nfc = unicodedata.normalize("NFC", "caf\u00e9.md")
open(os.path.join(d, nfd), "w").write("x")
print("created as NFD:", nfd.encode("utf-8"), "NFC form:", nfc.encode("utf-8"))
print("listdir returns:", [n.encode("utf-8") for n in os.listdir(d)])
for label, name in (("NFC", nfc), ("NFD", nfd)):
    dfd = os.open(d, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.close(os.open(name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=dfd)); print("openat with", label, "name: found")
    except OSError as e:
        print("openat with", label, "name:", e)

os.system("mount | grep 'System/Volumes/Data ' | sed 's/.*(\\([a-z]*\\),.*/data volume type: \\1/'")
