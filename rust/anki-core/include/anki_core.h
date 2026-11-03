/*
 * Anki's portable C ABI for Anki rslib.
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

#ifndef ANKI_CORE_H
#define ANKI_CORE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct {
  uint8_t *data;
  size_t len;
  size_t capacity;
} AnkiBuffer;

typedef struct {
  int32_t status;
  AnkiBuffer payload;
} AnkiResult;

typedef struct {
  int32_t status;
  void *handle;
  AnkiBuffer error;
} AnkiOpenResult;

typedef struct {
  int32_t status;
  void *handle;
  AnkiBuffer error;
} AnkiSessionResult;

#ifdef __cplusplus
extern "C" {
#endif

AnkiOpenResult anki_backend_open(const uint8_t *input, size_t input_len);

AnkiResult anki_backend_run(
    void *handle,
    uint32_t service,
    uint32_t method,
    const uint8_t *input,
    size_t input_len);

void anki_backend_close(void *handle);
void anki_buffer_free(AnkiBuffer buffer);
AnkiResult anki_core_info(void);

/* High-level collection session: review / schedule / sync. All payloads are
 * UTF-8 JSON. `op` is a NUL-terminated operation name (e.g. "nextCard"). */
AnkiSessionResult anki_session_open(const uint8_t *input, size_t input_len);

AnkiResult anki_session_run(
    void *handle,
    const char *op,
    const uint8_t *input,
    size_t input_len);

void anki_session_close(void *handle);


#ifdef __cplusplus
}
#endif

#endif
