"""read_ext_probe.py의 문서 변환 픽스처(zip+XML은 파이썬 zipfile로 직접 만든다)."""
import json, zipfile

CT = '<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>'


def make(w):
    nb = {"cells": [{"cell_type": "markdown", "source": ["# Title\n", "text"]},
                    {"cell_type": "code", "source": ["print(1)\n", "x=2"], "outputs": [{"output_type": "stream", "text": ["1\n"]},
                     {"output_type": "execute_result", "data": {"text/plain": ["2"]}},
                     {"output_type": "error", "ename": "E", "evalue": "boom", "traceback": ["tb"]}]},
                    {"cell_type": "raw", "source": "raw cell"}],
          "metadata": {"kernelspec": {"language": "python"}}}
    json.dump(nb, open(f"{w}/n.ipynb", "w"))
    with zipfile.ZipFile(f"{w}/d.xlsx", "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", CT)
        z.writestr("xl/workbook.xml", '<workbook xmlns:r="r"><sheets><sheet name="S1" sheetId="1" r:id="rId1"/><sheet name="Empty" sheetId="2" r:id="rId2"/></sheets></workbook>')
        z.writestr("xl/_rels/workbook.xml.rels", '<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Target="worksheets/sheet2.xml"/></Relationships>')
        z.writestr("xl/sharedStrings.xml", '<sst><si><t>Name</t></si><si><r><t>Ri</t></r><r><t>ch</t></r></si></sst>')
        z.writestr("xl/worksheets/sheet1.xml", '<worksheet><sheetData><row><c t="s"><v>0</v></c><c t="s"><v>1</v></c></row><row><c><v>1.50</v></c><c t="b"><v>1</v></c><c t="inlineStr"><is><t>in</t></is></c></row></sheetData></worksheet>')
        z.writestr("xl/worksheets/sheet2.xml", '<worksheet><sheetData/></worksheet>')
    with zipfile.ZipFile(f"{w}/d.pptx", "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", CT)
        z.writestr("ppt/presentation.xml", '<p:presentation xmlns:p="p" xmlns:r="r"><p:sldIdLst><p:sldId id="1" r:id="rId1"/></p:sldIdLst></p:presentation>')
        z.writestr("ppt/_rels/presentation.xml.rels", '<Relationships><Relationship Id="rId1" Target="slides/slide1.xml"/></Relationships>')
        sp = lambda t: f'<p:sp><p:txBody><a:p><a:r><a:t>{t}</a:t></a:r></a:p></p:txBody></p:sp>'
        z.writestr("ppt/slides/slide1.xml", f'<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree>{sp("Title")}{sp("Body")}</p:spTree></p:cSld></p:sld>')
        z.writestr("ppt/notesSlides/notesSlide1.xml", f'<p:notes xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree>{sp("note text")}</p:spTree></p:cSld></p:notes>')
    open(f"{w}/bad.docx", "wb").write(b"not a zip")
    open(f"{w}/empty.docx", "wb").write(b"")
    open(f"{w}/d.rtf", "w").write(r"{\rtf1\ansi Hello}")
    open(f"{w}/d.pdf", "wb").write(b"%PDF-1.4\n%%EOF\n")
    open(f"{w}/d.doc", "wb").write(b"\xd0\xcf\x11\xe0junk")
    with zipfile.ZipFile(f"{w}/d.docx", "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", CT)
    with zipfile.ZipFile(f"{w}/d.epub", "w") as z:
        z.writestr("mimetype", "application/epub+zip")
