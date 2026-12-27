# Remaining work

- OCR and PNG import require additional decoders or tools. JPEG import ignores EXIF orientation.
- Password-protected PDFs that Poppler cannot inspect need a separate secrets workflow.
- Verify office formats and macro restrictions on a host with working LibreOffice.
- Like filesystem, path checks assume directories are not swapped concurrently.
  Process isolation and disk quotas need host support.
