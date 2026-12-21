"""Generate a mixed PDF, then check its reduced copy."""
import random
import sys
import pymupdf as pdf

if sys.argv[1] == "create":
    doc = pdf.open()
    page = doc.new_page()
    page.insert_text((50, 50), "Keep this text")
    page.draw_line((50, 55), (150, 55))
    page.insert_link(dict(kind=pdf.LINK_URI, **{"from": pdf.Rect(50, 30, 150, 55)}, uri="https://example.org/"))
    pix = pdf.Pixmap(pdf.csRGB, 900, 600, random.Random(42).randbytes(900 * 600 * 3), False)
    x = page.insert_image((50, 80, 266, 224), stream=pix.tobytes("jpeg"))
    page.insert_image((50, 250, 158, 322), xref=x)
    # Lossless second image, reused JPEG on a rotated page.
    page = doc.new_page()
    page.insert_image((50, 80, 266, 224), xref=x)
    pix.clear_with(130)
    page.insert_image((50, 250, 266, 394), pixmap=pix)
    page.set_rotation(90)
    doc.save(sys.argv[2])
else:
    doc = pdf.open(sys.argv[2])
    assert len(doc) == 2 and doc[1].rotation == 90
    assert "Keep this text" in doc[0].get_text()
    assert doc[0].get_links()[0]["uri"] == "https://example.org/"
    assert doc[0].get_drawings()
    for page in doc:
        assert len(page.get_image_info()) == 2
        for image in page.get_image_info():
            assert (image["width"], image["height"]) == (600, 400), image
        page.get_pixmap()
