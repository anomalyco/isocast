#ifndef ISOM_SYS_H
#define ISOM_SYS_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

int32_t isom_harden_parent(int32_t parent_pid, uint8_t *err, size_t err_cap);
int32_t isom_setup_records(void);
int32_t isom_read_in(uint8_t *buf, size_t len);
int32_t isom_write_rec(const uint8_t *head, size_t head_len,
                       const uint8_t *body, size_t body_len);
int32_t isom_read_file_prefix(const uint8_t *path, size_t path_len,
                              uint8_t *out, size_t cap);
bool isom_path_exists(const uint8_t *path, size_t path_len);
int isom_media_fd(void);
int isom_open_media_fd(const uint8_t *path, size_t path_len);
uint32_t isom_cpu_count(void);
uint64_t isom_now_ns(void);
void isom_sleep_ms(uint32_t ms);

#endif