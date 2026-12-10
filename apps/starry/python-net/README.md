# python-net — Python web-framework carpet

Industrial-grade, on-target test of a set of Python web / ASGI / GraphQL frameworks, run by
**CPython 3.14** (musl-native) on StarryOS across all four architectures (x86_64 / aarch64 /
riscv64 / loongarch64).

Each module is a self-contained carpet that exercises one framework's public API surface
(hundreds of exact-value assertions). Django is driven through `django.test.Client` against an
in-memory sqlite DB; FastAPI is driven both in-process (raw ASGI) and through a **real uvicorn
ASGI server over IPv4 loopback**; Strawberry executes real GraphQL operations. A module prints
an anchored `*_DONE` marker only when its internal fail count is zero; `run_all.py` runs every
module and emits `TEST PASSED` only when all of them pass (no skip).

## Run

```
cargo xtask starry app qemu -t python-net --arch x86_64
cargo xtask starry app qemu -t python-net --arch aarch64
cargo xtask starry app qemu -t python-net --arch riscv64
cargo xtask starry app qemu -t python-net --arch loongarch64
```

`prebuild.sh` 通过 qemu-user-static 在基础镜像暂存目录中安装目标架构的 CPython 3.14
和框架 APK（包括原生 `pydantic-core`），再把 `assets/` 中与架构无关的 wheels 解压到
site-packages，最后将解释器、共享库、标准库、依赖和测试程序复制到本次应用的 overlay。

`graphql-core` 固定使用随仓库提供的 **3.2.6** wheel，与 `strawberry-graphql 0.316.0`
及现有测试保持一致。Alpine edge 的 `py3-graphql-core 3.3.0` 不再从 `graphql.execution`
导出 Strawberry 所需的 `ExecutionContext`，会在执行测试前发生导入错误，因此不再通过
滚动 APK 源安装该依赖。其他框架的 APK 版本仍随 edge 更新；下表中的这些版本为原始测试参考版本。

固定资源：`assets/graphql_core-3.2.6-py3-none-any.whl`，来源为
[PyPI graphql-core 3.2.6](https://pypi.org/project/graphql-core/3.2.6/)，SHA256：
`78b016718c161a6fb20a7d97bbf107f331cd1afe53e45566c59f776ed7f0b45f`。

## Coverage

| module | framework | dimension | marker |
|:--|:--|:--|:--|
| django | Django 4.2.30 | routing / converters / views / ORM (sqlite) / templates / forms / middleware / signing / cache via `test.Client` | `DJANGO_DONE` |
| fastapi | FastAPI 0.121.2 + uvicorn 0.38.0 + Pydantic 2.12.3 | routing / path-query-body params + type coercion / 422 validation / deps / middleware / OpenAPI + **real uvicorn ASGI server over loopback** | `FASTAPI_DONE` |
| strawberry | strawberry-graphql 0.316.0 (graphql-core 3.2.6) | schema / types / queries / mutations / enums / interfaces / unions / custom scalars / async resolvers / introspection / errors | `STRAWBERRY_DONE` |

测试源码位于 `python/`；框架由 `prebuild.sh` 从 Alpine edge APK 与 `assets/` 中固定的
GraphQL-core、Strawberry 和 cross-web wheels 准备。
