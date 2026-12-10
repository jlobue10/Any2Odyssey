/* SPDX-License-Identifier: MIT */
#ifndef A2O_IMAGE_HEADER_H
#define A2O_IMAGE_HEADER_H

/* The NT offset comes from the image. Validate it against the mapped header
 * region before using it to find SizeOfImage or the import directory.
 *
 * IMAGE_NT_OPTIONAL_HDR_MAGIC is the magic of the build's own word size: winnt.h defines it as the
 * PE32+ one (0x20b) under _WIN64, which is how setup.sh builds every module of the set-up, and as the
 * PE32 one (0x10b) otherwise. So it names the images whose fields IMAGE_NT_HEADERS reads where they
 * are, and an image of the other size is turned away. The line below holds a build to that: it is
 * compiled against the real headers by the compile check of CI, and against the stand-ins of
 * tests/test-image-header.c. */
_Static_assert(IMAGE_NT_OPTIONAL_HDR_MAGIC ==
                   (sizeof(((const IMAGE_NT_HEADERS *)0)->OptionalHeader) == 240 ? 0x20b : 0x10b),
               "IMAGE_NT_OPTIONAL_HDR_MAGIC is not the magic of the layout IMAGE_NT_HEADERS reads");
static const IMAGE_NT_HEADERS *checked_image_header(const BYTE *base)
{
    MEMORY_BASIC_INFORMATION region;
    const IMAGE_DOS_HEADER *dos;
    const IMAGE_NT_HEADERS *nt;
    if (!base || VirtualQuery(base, &region, sizeof region) != sizeof region ||
        region.BaseAddress != base || region.AllocationBase != base ||
        region.State != MEM_COMMIT || region.Type != MEM_IMAGE ||
        (region.Protect & (PAGE_GUARD | PAGE_NOACCESS)) ||
        region.RegionSize < sizeof(IMAGE_DOS_HEADER) || region.RegionSize < sizeof(*nt))
        return NULL;
    dos = (const IMAGE_DOS_HEADER *)base;
    if (dos->e_magic != IMAGE_DOS_SIGNATURE || dos->e_lfanew < (LONG)sizeof(*dos) ||
        (SIZE_T)dos->e_lfanew > region.RegionSize - sizeof(*nt))
        return NULL;
    nt = (const IMAGE_NT_HEADERS *)(base + dos->e_lfanew);
    if (nt->Signature != IMAGE_NT_SIGNATURE ||
        nt->FileHeader.SizeOfOptionalHeader < sizeof(nt->OptionalHeader) ||
        nt->OptionalHeader.Magic != IMAGE_NT_OPTIONAL_HDR_MAGIC ||
        nt->OptionalHeader.NumberOfRvaAndSizes <= IMAGE_DIRECTORY_ENTRY_IMPORT)
        return NULL;
    return nt;
}
#endif
