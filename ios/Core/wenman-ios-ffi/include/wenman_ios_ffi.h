#ifndef WENMAN_IOS_FFI_H
#define WENMAN_IOS_FFI_H

/*
 * 文漫 Rust engine 的 iOS C ABI。
 * 所有返回的 char * 都由 wenman-engine 分配，调用方必须用
 * wenman_engine_string_free 释放。
 */

#ifdef __cplusplus
extern "C" {
#endif

char *wenman_engine_version(void);
char *wenman_engine_greet(const char *name);
char *wenman_telegram_invoke(const char *request_json);
void wenman_engine_string_free(char *value);

#ifdef __cplusplus
}
#endif

#endif /* WENMAN_IOS_FFI_H */
