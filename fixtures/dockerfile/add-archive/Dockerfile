# ADD of local archives: every compression, and the corners where extractors differ.
# scripts/add-archive-fixture.py writes them.
FROM scratch
ADD release.tar.gz /gz
ADD release.tar.bz2 /bz2/
ADD --chown=33:44 release.tar.xz /xz
ADD --chmod=0600 release.tar.zst /zst
ADD no-suffix not-really.tar.gz gzipped-text.gz /mixed/
ADD --unpack=false no-suffix /kept.tar
COPY no-suffix /copied.tar
ADD corners.tar /corners

# Over what the image holds.
ADD image.tar /img
ADD over.tar /img
ADD again.tar /img
WORKDIR /img
ADD no-suffix .
