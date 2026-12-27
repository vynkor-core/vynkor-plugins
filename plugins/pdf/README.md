# PDF

Set `PDF_PLUGIN_ALLOWED_ROOTS` to comma-separated existing absolute directories.
Access defaults to denied. Use absolute paths and existing output directories.
Each file is published via a temporary file and a no-replace hard link.
A failed batch may leave earlier pages in place.

Install Poppler utilities for all operations, Ghostscript for compression and JPEG
import, and LibreOffice for office documents. Use trusted documents and updated
tools. The private LibreOffice profile disables macro execution and sets Very High security with no
user trusted locations. File path checks do not isolate external converters.

- `pdf_status` reports root configuration, without probing installed programs.
- `pdf_info` returns pages, size in bytes, title and encryption flag for readable PDFs.
- `pdf_text` extracts selectable text, default 10,000 characters, maximum 100,000.
- `pdf_merge` combines 2–50 files in order. `pdf_split` extracts pages into one file.
- `pdf_compress` accepts screen, ebook or printer. Size can increase.
- `pdf_to_images` writes page-1.png or page-1.jpg etc. Choose png or jpeg and
  72–300 dpi (default 150), up to 100 images.
- `images_to_pdf` accepts 1–50 RGB or grayscale JPEGs up to 50 megapixels each.
- `document_to_pdf` accepts DOCX, XLSX, PPTX, ODT, RTF and TXT.

Select increasing page ranges like `1-3,7`. Text and rendering default to all pages.
Limits per request are 100 MiB total input, 500 PDF pages, 120 seconds for
async work and 2 MB stdout per invocation. Output files are checked against
300 MiB each before publication. Allow extra disk space for intermediate files.
