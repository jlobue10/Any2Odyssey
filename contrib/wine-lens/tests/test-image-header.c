/* SPDX-License-Identifier: MIT
 * Run the mapped-PE-header validation (src/image-header.h) over synthetic images.
 *
 * The check guards the two import patchers (connreset.c's route_import, weaver-host.c's patch_import):
 * a corrupt or hostile directory must make them skip the module instead of reading or writing outside
 * the image it mapped. These tests feed it a well-formed header of the build's own size and every
 * malformed corner the validation claims to catch. The stand-ins below are those of a 64-bit build,
 * which is what setup.sh makes (x86_64-w64-mingw32-gcc): there winnt.h defines
 * IMAGE_NT_OPTIONAL_HDR_MAGIC as the PE32+ magic, so a PE32+ header is taken and a PE32 one is not.
 *
 * No Windows, Wine or hardware is needed: the loader's types and VirtualQuery are stood in for here,
 * as the other native tests of this folder do. What the real loader maps is a hardware check, and
 * that the real IMAGE_NT_OPTIONAL_HDR_MAGIC is the one stood in for here is held by the header's own
 * _Static_assert where the real headers are (the compile check of CI).
 */
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

/* ---- stand-ins for the windows.h types the header reads ---- */
typedef unsigned char BYTE;
typedef uint16_t WORD;
typedef int32_t LONG;
typedef uint32_t DWORD;
typedef size_t SIZE_T;

#define MEM_COMMIT 0x1000
#define MEM_PRIVATE 0x20000
#define MEM_IMAGE 0x1000000
#define PAGE_READWRITE 0x04
#define PAGE_GUARD 0x100
#define PAGE_NOACCESS 0x01

#define IMAGE_DOS_SIGNATURE 0x5A4D /* "MZ" */
#define IMAGE_NT_SIGNATURE 0x4550  /* "PE\0\0" */
#define IMAGE_NT_OPTIONAL_HDR32_MAGIC 0x10b
#define IMAGE_NT_OPTIONAL_HDR64_MAGIC 0x20b
/* As winnt.h has it under _WIN64, beside the 64-bit IMAGE_NT_HEADERS below. */
#define IMAGE_NT_OPTIONAL_HDR_MAGIC IMAGE_NT_OPTIONAL_HDR64_MAGIC
#define IMAGE_DIRECTORY_ENTRY_IMPORT 1

/* The real IMAGE_DOS_HEADER is 64 bytes with e_lfanew at 0x3C; so is this one. */
typedef struct {
    WORD e_magic;
    char _reserved[58];
    LONG e_lfanew;
} IMAGE_DOS_HEADER;

/* The real PE32+ optional header: Magic at 0, NumberOfRvaAndSizes at 0x74, 240 bytes in all. */
typedef struct {
    WORD Magic;
    char _pad[114];
    DWORD NumberOfRvaAndSizes;
    char _pad2[240 - 120];
} IMAGE_OPTIONAL_HEADER64;

/* The real IMAGE_FILE_HEADER is 20 bytes with SizeOfOptionalHeader at 16. */
typedef struct {
    WORD Manufacturer;
    WORD NumberOfSections;
    DWORD TimeDateStamp;
    DWORD PointerToSymbolTable;
    DWORD NumberOfSymbols;
    WORD SizeOfOptionalHeader;
    WORD Characteristics;
} IMAGE_FILE_HEADER;

/* The real x64 IMAGE_NT_HEADERS (aliased from IMAGE_NT_HEADERS64 under _WIN64) is 264 bytes. */
typedef struct {
    DWORD Signature;
    IMAGE_FILE_HEADER FileHeader;
    IMAGE_OPTIONAL_HEADER64 OptionalHeader;
} IMAGE_NT_HEADERS;

typedef struct {
    void *BaseAddress;
    void *AllocationBase;
    size_t RegionSize;
    DWORD State;
    DWORD Protect;
    DWORD Type;
} MEMORY_BASIC_INFORMATION;

/* What the stand-in VirtualQuery answers with, set by the tests. */
static void *query_base, *query_alloc_base;
static size_t query_region_size;
static DWORD query_state = MEM_COMMIT, query_type = MEM_IMAGE, query_protect = PAGE_READWRITE;
static int query_short;

static size_t VirtualQuery(const void *address, MEMORY_BASIC_INFORMATION *info, size_t size)
{
    (void)address;
    *info = (MEMORY_BASIC_INFORMATION){ query_base, query_alloc_base, query_region_size, query_state,
                                        query_protect, query_type };
    return query_short ? size - 1 : size;
}

#include "../src/image-header.h"

/* ---- the synthetic image ---- */
static unsigned char image[4096];

/* Lays out DOS headers at 0 and NT headers at 128 with the given fields, describes the buffer as a
 * committed image region, and returns a pointer to the NT headers for the tests to alter. */
static IMAGE_NT_HEADERS *make_image(WORD magic, WORD size_of_optional, DWORD rva_and_sizes)
{
    memset(image, 0, sizeof image);
    IMAGE_DOS_HEADER *dos = (IMAGE_DOS_HEADER *)image;
    dos->e_magic = IMAGE_DOS_SIGNATURE;
    dos->e_lfanew = 128;
    IMAGE_NT_HEADERS *nt = (IMAGE_NT_HEADERS *)(image + 128);
    nt->Signature = IMAGE_NT_SIGNATURE;
    nt->FileHeader.SizeOfOptionalHeader = size_of_optional;
    nt->OptionalHeader.Magic = magic;
    nt->OptionalHeader.NumberOfRvaAndSizes = rva_and_sizes;
    query_base = image;
    query_alloc_base = image;
    query_region_size = sizeof image;
    query_state = MEM_COMMIT;
    query_type = MEM_IMAGE;
    query_protect = PAGE_READWRITE;
    query_short = 0;
    return nt;
}

#define OPT_SIZE ((WORD)sizeof(IMAGE_OPTIONAL_HEADER64))

int main(void)
{
    /* A well-formed PE32+ header is taken: this is what every module of the deployment is, and what
     * both patchers must be able to read. */
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    assert(checked_image_header(image) == (const IMAGE_NT_HEADERS *)(image + 128));
    assert(IMAGE_NT_OPTIONAL_HDR_MAGIC == IMAGE_NT_OPTIONAL_HDR64_MAGIC);

    /* A PE32 header is not, whatever it says of its optional header's size: a 64-bit build would
     * read its fields at the wrong offsets. (A real one says 224, and fails that check as well.) */
    make_image(IMAGE_NT_OPTIONAL_HDR32_MAGIC, OPT_SIZE, 16);
    assert(checked_image_header(image) == NULL);
    make_image(IMAGE_NT_OPTIONAL_HDR32_MAGIC, 224, 16);
    assert(checked_image_header(image) == NULL);

    /* A magic that is neither is not. */
    make_image(0x999, OPT_SIZE, 16);
    assert(checked_image_header(image) == NULL);
    make_image(0, OPT_SIZE, 16);
    assert(checked_image_header(image) == NULL);

    /* The DOS signature must be "MZ". */
    IMAGE_NT_HEADERS *nt = make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    (void)nt;
    ((IMAGE_DOS_HEADER *)image)->e_magic = 0x1234;
    assert(checked_image_header(image) == NULL);

    /* e_lfanew must point inside the region: not before the DOS header, not past the NT headers. */
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    ((IMAGE_DOS_HEADER *)image)->e_lfanew = sizeof(IMAGE_DOS_HEADER) - 1;
    assert(checked_image_header(image) == NULL);
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    query_region_size = 128 + sizeof(IMAGE_NT_HEADERS); /* the NT headers at 128 just fit */
    assert(checked_image_header(image) != NULL);
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    query_region_size = 128 + sizeof(IMAGE_NT_HEADERS) - 1;
    assert(checked_image_header(image) == NULL);
    /* A negative e_lfanew is caught by the signed lower bound before the unsigned one can wrap. */
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    ((IMAGE_DOS_HEADER *)image)->e_lfanew = -1;
    assert(checked_image_header(image) == NULL);

    /* The NT signature must be "PE\0\0". */
    nt = make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    nt->Signature = 0;
    assert(checked_image_header(image) == NULL);

    /* The optional header must be as large as the build reads it as. */
    nt = make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    nt->FileHeader.SizeOfOptionalHeader = OPT_SIZE - 1;
    assert(checked_image_header(image) == NULL);

    /* There must be room for the import directory. */
    nt = make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, IMAGE_DIRECTORY_ENTRY_IMPORT);
    (void)nt;
    assert(checked_image_header(image) == NULL);
    nt = make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 0);
    (void)nt;
    assert(checked_image_header(image) == NULL);

    /* The region must be committed memory of an image, and neither guarded nor no-access. */
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    query_state = MEM_PRIVATE;
    assert(checked_image_header(image) == NULL);
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    query_type = MEM_PRIVATE;
    assert(checked_image_header(image) == NULL);
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    query_protect = PAGE_READWRITE | PAGE_GUARD;
    assert(checked_image_header(image) == NULL);
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    query_protect = PAGE_READWRITE | PAGE_NOACCESS;
    assert(checked_image_header(image) == NULL);

    /* The region must hold the DOS header and the NT headers it is asked for. */
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    query_region_size = sizeof(IMAGE_DOS_HEADER) - 1;
    assert(checked_image_header(image) == NULL);
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    query_region_size = sizeof(IMAGE_NT_HEADERS) - 1;
    assert(checked_image_header(image) == NULL);
    /* e_lfanew is checked against the region's own size: an offset that does not leave room for
     * the NT headers is turned away even inside a region that holds them. */
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    query_region_size = 300;
    ((IMAGE_DOS_HEADER *)image)->e_lfanew = 100; /* 100 + 264 > 300 */
    assert(checked_image_header(image) == NULL);

    /* The base must be the region's own base and allocation base. */
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    query_alloc_base = (char *)image + 4096;
    assert(checked_image_header(image) == NULL);

    /* A query that does not answer with the whole region description is no answer. */
    make_image(IMAGE_NT_OPTIONAL_HDR64_MAGIC, OPT_SIZE, 16);
    query_short = 1;
    assert(checked_image_header(image) == NULL);

    /* Nothing at all. */
    assert(checked_image_header(NULL) == NULL);

    printf("ok\n");
    return 0;
}