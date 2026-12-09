/* SPDX-License-Identifier: MIT */
#ifndef A2O_IMAGE_HEADER_H
#define A2O_IMAGE_HEADER_H

/* The NT offset comes from the image. Validate it against the mapped header
 * region before using it to find SizeOfImage or the import directory. */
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
