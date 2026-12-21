"""Private helper. Input is a length-prefixed PDF followed by optional JPEGs."""
import math
import sys
import pymupdf as pdf

source = sys.stdin.buffer
out = sys.stdout.buffer
pdf.TOOLS.mupdf_display_errors(False)


def images(doc):
    # Shared objects need enough pixels for their largest placement.
    found = {}
    for page in doc:
        for info in page.get_image_info(xrefs=True):
            x = info["xref"]
            if not x or min(info["width"], info["height"]) < 16:
                continue
            key = lambda name: doc.xref_get_key(x, name)[1]
            if (info["colorspace"] not in (1, 3) or info.get("has-mask")
                    or key("BitsPerComponent") != "8"
                    or any(key(k) != "null" for k in ("SMask", "Mask", "Decode", "ImageMask", "SMaskInData"))):
                continue
            a, b, c, d, _, _ = info["transform"]
            scale = max(math.hypot(a, b) / info["width"], math.hypot(c, d) / info["height"])
            if scale > 0:
                found[x] = min(found.get(x, 65535), max(1, round(72 / scale)))
    return found


def run():
    doc = pdf.open(stream=source.read(int(source.readline())), filetype="pdf")
    if doc.is_encrypted or doc.needs_pass or doc.get_sigflags() > 0:
        raise ValueError("Signed or password-protected PDF")
    objects = images(doc)
    if not objects:
        raise ValueError("No supported images in this PDF")
    if sys.argv[1] == "read":
        for x, dpi in objects.items():
            raw = doc.xref_stream_raw(x)
            if doc.xref_get_key(x, "Filter")[1] == "/DCTDecode" and doc.xref_get_key(x, "ColorSpace")[1] in ("/DeviceRGB", "/DeviceGray"):
                data = raw
            else:
                data = pdf.Pixmap(pdf.csRGB, pdf.Pixmap(doc, x)).tobytes("png")
            out.write(f"{dpi} {len(raw)} {len(data)}\n".encode())
            out.write(data)
        return
    for x in objects:
        width, height, size = map(int, source.readline().split())
        data = source.read(size)
        if len(data) != size:
            raise ValueError("Incomplete image")
        doc.update_stream(x, data, compress=False)
        for key, value in dict(Width=width, Height=height, ColorSpace="/DeviceRGB",
                               Filter="/DCTDecode", DecodeParms="null").items():
            doc.xref_set_key(x, key, str(value))
    out.write(doc.tobytes(garbage=1))


try:
    run()
except Exception as error:
    sys.exit(str(error))
