# 默认未执行的已知失败探针

此前列出的 `test-io-getevents` 和 `test-io-submit` 已在 syscall 测试迁移中退出；相关覆盖缺口见 `scripts/test/ltp-syscalls/migration.csv`。

旧表列出的 `test-mt-execve`、`test-ptrace-exec-stop`、`test-sigqueueinfo` 已经安装到默认目录。
