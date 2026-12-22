#ifndef KVSPACE_DURABLE_H
#define KVSPACE_DURABLE_H
#include <kvspace/kvspace.h>
#ifdef __cplusplus
extern "C" {
#endif
int kvspaceRead(void *handle, const void *key, uint64_t length, const kvspace_anchor_t *anchor,
                kvspace_key_format_t format, void *destination, uint64_t capacity,
                uint64_t from, uint64_t offset, uint64_t bytes);
int kvspaceWrite(void *handle, const void *key, uint64_t length, const kvspace_anchor_t *anchor,
                 kvspace_key_format_t format, const void *source, uint64_t capacity,
                 uint64_t from, uint64_t offset, uint64_t bytes);
#ifdef __cplusplus
}
#endif
#endif
