# Matriz de suporte por backend

**Status:** evidência operacional, não certificação universal.
**Data da medição:** 2026-12-09.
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
| JavaScript | 36/36 | 0 | 36/36 | Bundle ESM; requer Node com ESM. Módulos de host (`env`, `fs`, `sh`) são recusados na compilação com `AIPO_COMPILE_JS_UNSUPPORTED` |
| WebAssembly | 36/36 | — | 36/36 | Cobre o corpus inteiro: closures com captura compartilhada (ABI uniforme `(i64..) -> i64`), módulo `string` completo (NFC, case folding, trim Unicode), `Dict` posicional, `time`, `encoding` completo (base64/base64url/hex/utf8 com falhas recuperáveis), `Bytes.decode`/`String.encode`, `log`, `path`, `binary` (endians explícitos, varint), `random` (SplitMix64 determinístico, módulo e `Rng`), `url.parse`, `json` (parse/stringify com redação de erro serde), prelude `copy`/`same`/`some`, `dict.get` com sentinela por tipo, `await`/`task.spawn`/`task.all`/`race`/`timeout`/groups e contratos `T?`. Recusas que restarem continuam declaradas com `AIPO_COMPILE_WASM_UNSUPPORTED` e a receita `use --engine=vm` |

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
| par de operandos provadamente inválido (`"a" + 1`, `"a" < 1`, `[1] + 1`) | `AIPO_RT_TYPE_MISMATCH` | código de pânico 6, guard estático antes de avaliar o par |
| operando opcional valendo `none` (`none + 1`, `[1].find(2) + 1`, `T?` chamado com `none`) | `AIPO_RT_TYPE_MISMATCH` | código de pânico 6, guard de runtime no sentinela/ponteiro nulo |
| ciclo de `await` entre tasks | `AIPO_RT_AWAIT_CYCLE` | código de pânico 7, guarda no driver quando a task já está `Running` |
| falha não tratada ao fim do programa | `AIPO_RT_FAILURE_UNCAUGHT` | `__aipo_failure_status`/`__aipo_failure_msg` lidos depois de `__top_level__` |
| divisão ou módulo por zero (`/`, `//`, `%`, inclusive `0.0 / 0.0`) | `AIPO_RT_DIV_ZERO` | código de pânico 8, guard sobre o divisor |
| `math.sqrt` de número negativo | `AIPO_RT_FAILURE_UNCAUGHT` | falha recuperável nos globais 2/3; `or_else` a consome |
| entrada inválida em `encoding.*`/`Bytes.decode` (UTF-8, base64, hex) | `AIPO_RT_FAILURE_UNCAUGHT` | falha recuperável nos globais 2/3 com a redação da VM; `or_else` a consome quando o fallback tem o mesmo tipo de handle |
| combustível esgotado | `AIPO_RT_OVERFLOW` | trap nomeado no runner |

O guard do código 6 é estático quando o par inteiro é conhecido na compilação. Como o backend
não tem tags de tipo em tempo de execução, um operando opcional (`T?`) passa por um guard de
runtime que compara o sentinela `none`/ponteiro nulo antes da operação — por isso
`[1].find(2) + 1` falha com o mesmo código da VM em vez de somar o sentinela. Um `unreachable`
que não passou por `emit_trap` (acesso fora da tabela, por exemplo) continua saindo como trap
bruto do Wasmtime — o runner só nomeia o que o emissor marcou.

Uma falha pendente é verificada em todo limite de statement, como o `CheckFailure` da VM: o
programa para no statement que a levantou, sem executar os seguintes.

## Limites residuais do WebAssembly

Medição de 2026-12-04 sobre os 30 fixtures de `docs/conformance/diagnostics`: os quatro
motores distinguem os 30. O Wasm reporta 23 com o mesmo código de diagnóstico da VM de pilha e
recusa os outros 7 na compilação, com `AIPO_COMPILE_WASM_UNSUPPORTED` declarado em vez de
executar com outra saída:

| Fixture | Situação | Motivo |
| --- | --- | --- |
| `08_runtime_mutation_during_iteration` | recusa na compilação | corpo de `each` muta a coleção que itera |
| `12_runtime_contract_violation` | recusa na compilação | argumento contradiz o contrato de parâmetro |
| `13_runtime_return_contract` | recusa na compilação | local pode guardar tipo incompatível com o contrato de retorno |
| `17_runtime_interface_contract` | recusa na compilação | struct não expõe a operação declarada pela interface |
| `18_runtime_interface_arity` | recusa na compilação | operação da interface com aridade diferente |
| `21_runtime_overflow_literal` | recusa na compilação | literal fora da faixa `Int` |
| `22_runtime_overflow_unrepresentable` | recusa na compilação | literal não representável |

A recusa é declarada, não saída divergente: o backend se nega a produzir um binário que não
reproduziria a semântica da VM. As checagens são as que o fonte prova — mutação direta da
coleção iterada, struct conhecido contra interface, e o conjunto de tipos que um local pode
guardar em cada retorno. O que depende de identidade de runtime (mutação por chamada
indireta, ciclo construído em tempo de execução) continua sendo verificado pela VM, não pelo
Wasm.

Divergências conhecidas fora do corpus, todas declaradas ou restritas:

| Situação | VM | WebAssembly |
| --- | --- | --- |
| `dict`/`list` com valores de tipos misturados | heterogêneo | slot tipado: leituras fora do kind aprendido do container imprimem/guardam errado (limitação prévia, não do `get`/`stringify`); ciclo escondido atrás de elemento escalar tipado não é detectado pelo `stringify` |
| operações sobre valor de `json.parse` (`v + 1`, `v == 1`, `v is Int`) | operam no valor desembrulhado | recusa na compilação: a tag do nó só é legível por print/index/campo/`len`/`stringify` |
| Float integral com |valor| ≥ 2^63 em `String(f)`, display ou `stringify` | imprime a expansão decimal exata | trap de overflow no helper de texto do backend (limitação prévia do `float_to_str`) |
| `xs.len` sem chamada | valor de método; imprime `<fn len>` | lê a contagem; guardar e chamar (`let f = xs.len; f()`) cai em trap — `xs.len()` funciona |
| `or_else` com operandos de tipos diferentes | aceita; o fallback só roda em falha | recusa na compilação: um único tipo de resultado no slot — inclusive `Bytes or_else String`, cujos handles `i32` imprimem diferente (`<bytes>` vs payload) |
| mensagem de um trap | texto específico da operação (`expected Int, Float, String, List, or Duration, found none and Int`) | mesmo código `AIPO_RT_*` e mesmo exit; o trap sai como `type mismatch` genérico. As mensagens de falha recuperável (`math.clamp bounds are inverted: 3 > 0`) são montadas na compilação com os valores, como na VM |

Um `Int?` no Wasm usa `i64::MIN` como sentinela de `none`, porque `Int` é limitado a
±(2^53−1) e `0` é um índice válido: `string.find("abc", "a")` responde `0`, e a ausência
responde o sentinela, que o `io.println` tipado imprime como `none`. Não troque esse
sentinela por zero.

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
