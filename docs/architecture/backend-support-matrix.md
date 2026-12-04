# Matriz de suporte por backend

**Status:** evidência operacional, não certificação universal.
**Data da medição:** 2026-12-04.
**Fonte:** `aipo plan`, `aipo check --wasm`, `aipo run --engine=vm|reg`, `cargo test --workspace` e corpus `docs/conformance/`.

## Como ler

- **Nativo** significa que o backend escolhido executou o programa sem fallback.
- **Fallback** significa que o plano selecionou a VM canônica com motivo explícito.
- **Saída igual** significa stdout idêntico ao `.stdout` commitado.
- A matriz mede o corpus e os exemplos deste repositório; não promete cobertura de toda a linguagem.

## Programas de conformance

| Backend | Cobertura nativa | Fallback | Saída igual | Observação |
| --- | ---: | ---: | ---: | --- |
| Stack VM | 36/36 | 0 | 36/36 | Referência de semântica |
| RegVM | 36/36 | 0 | 36/36 | Closures e `fn` aninhado com captura compartilham uma célula por local capturado; `async`/`await`, combinadores e grupos rodam nativos |
| JavaScript | 36/36 | 0 | 36/36 | Bundle ESM; requer Node com ESM |
| WebAssembly | 36/36 | — | 36/36 | Cobre o corpus inteiro: closures com captura compartilhada (ABI uniforme `(i64..) -> i64`), módulo `string` completo (NFC, case folding, trim Unicode), `Dict` posicional, `time`, `await`/`task.spawn`/`task.all`/`race`/`timeout`/groups e contratos `T?`. Recusas que restarem continuam declaradas com `AIPO_COMPILE_WASM_UNSUPPORTED` e a receita `use --engine=vm` |

## Exemplos executáveis

| Backend | Cobertura | Saída igual | Observação |
| --- | ---: | ---: | --- |
| Stack VM | 23/23 com `.stdout` | 23/23 | 3 exemplos de host não têm snapshot |
| RegVM | 23/23 nativos | 23/23 | Sem fallback nos exemplos com snapshot |
| JavaScript | 23/23 | 23/23 | O build grava `package.json` com `"type": "module"` |
| WebAssembly | 23/23 exemplos com `.stdout` | 23/23 | Programas de host sem snapshot continuam fora da medição |

## Outros subsistemas

| Área | Evidência | Limite |
| --- | --- | --- |
| C ABI | Testes Rust + harness C nativo + `header_sync` (36 exports) | Validar consumidor externo em cada plataforma |
| Pacotes | Testes de resolver, lock, cache, vendor e GitHub pinado | Sem registry público |
| Host ABI/Poppy | 14 testes Poppy verdes | Capabilities continuam deny-by-default |
| eGUI | 9 testes verdes | Adaptador headless, sem janela de SO |
| Game host | 43 testes de bridge + 3 de áudio | Executado em 2026-10-27 com `libasound2-dev` instalada no Linux |

## Reprodução

```sh
cargo test --locked
cargo test -p aipo-poppy
cargo test -p aipo-egui
target/debug/aipo plan docs/conformance/programs/01_hello.aipo
target/debug/aipo check examples/01_fizzbuzz.aipo --wasm
target/debug/aipo run docs/conformance/programs/01_hello.aipo --engine=reg
```

O plano Reg só seleciona o backend nativo quando o emissor e o verifier aceitam o IR e a
construção não depende de serviços canônicos ausentes. Quando há fallback, `aipo plan`
mostra o motivo. Não use a existência da flag como prova de paridade.
