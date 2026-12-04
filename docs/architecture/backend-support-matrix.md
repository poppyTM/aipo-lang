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

## Diagnóstico de falhas no WebAssembly

Um trap Wasm não carrega valor. Para não devolver um `unreachable` cru, o emissor grava o
código da falha no global exportado `__aipo_panic_code` imediatamente antes de cada trap, e o
runner traduz o código de volta para a linha canônica da VM. O global é o de índice 5; os
globais 0–4 continuam sendo heap, relógio virtual, status de falha, mensagem de falha e
ambiente de closure.

| Situação | Código | Mecanismo |
| --- | --- | --- |
| índice fora da lista | `AIPO_RT_INDEX_OUT_OF_RANGE` | código de pânico 1 |
| task cancelada | `AIPO_RT_CANCELLED` | código de pânico 2 |
| chave ausente em `Dict` | `AIPO_RT_KEY_NOT_FOUND` | código de pânico 3 |
| invariante violada | `AIPO_RT_TYPE_MISMATCH` | código de pânico 4 |
| memória esgotada | `AIPO_RT_OVERFLOW` | código de pânico 5 |
| argumento de tipo errado em `string.*`/`math.*` | `AIPO_RT_TYPE_MISMATCH` | código de pânico 6, guard estático no call site |
| falha não tratada ao fim do programa | `AIPO_RT_FAILURE_UNCAUGHT` | `__aipo_failure_status`/`__aipo_failure_msg` lidos depois de `__top_level__` |
| divisão por zero | `AIPO_RT_DIV_ZERO` | trap nomeado no runner |
| combustível esgotado | `AIPO_RT_OVERFLOW` | trap nomeado no runner |

O guard do código 6 é estático: o backend não tem tags de tipo em tempo de execução, então só
recusa o argumento quando o tipo já é conhecido na compilação. Um `unreachable` que não passou
por `emit_trap` (acesso fora da tabela, por exemplo) continua saindo como trap bruto do
Wasmtime — o runner só nomeia o que o emissor marcou.

## Limites residuais do WebAssembly

Medição de 2026-12-04 sobre os 30 fixtures de `docs/conformance/diagnostics`: a VM de pilha,
a RegVM e o bundle JS reportam os 30; o Wasm reporta 22. As oito diferenças são conhecidas:

| Fixture | Situação | Motivo |
| --- | --- | --- |
| `08_runtime_mutation_during_iteration` | executa até o fim sem detectar | falta guarda de mutação durante iteração |
| `13_runtime_return_contract` | executa até o fim sem detectar | sem tag de tipo para conferir o contrato de retorno |
| `17_runtime_interface_contract` | executa até o fim sem detectar | conferência estrutural de interface exige tag de tipo |
| `18_runtime_interface_arity` | executa até o fim sem detectar | idem |
| `27_runtime_await_cycle` | trap bruto do Wasmtime | sem detecção de ciclo de `await` |
| `12_runtime_contract_violation` | recusa na compilação | `AIPO_COMPILE_WASM_UNSUPPORTED` nomeia a violação de contrato em vez de executá-la |
| `21_runtime_overflow_literal` | recusa na compilação | `AIPO_COMPILE_WASM_UNSUPPORTED` recusa o literal fora da faixa `Int` |
| `22_runtime_overflow_unrepresentable` | recusa na compilação | `AIPO_COMPILE_WASM_UNSUPPORTED` recusa o literal inválido |

As três recusas são declaradas, não saída divergente: o backend se nega a produzir um binário
que não reproduziria a semântica da VM. Os cinco casos executados sem detectar são os que
faltam para paridade completa de diagnóstico — hoje eles produzem saída onde a VM encerra com
falha, então não use o Wasm como referência de contrato nesses casos.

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
