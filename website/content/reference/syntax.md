---
title: Sintaxe da implementação
description: Formas praticáveis, exemplos reais e diferenças com propostas normativas.
---

# Sintaxe do Aipo

Esta referência distingue **o código mantido nos exemplos do repositório** das propostas normativas para versões futuras. Isso evita aprender uma forma que seu compilador ainda não aceita.

## Elementos básicos

| Para fazer… | Escreva |
| --- | --- |
| Valor fixo | `let name = "ana"` |
| Estado mutável | `var count = 0` |
| Atualizar estado | `count = count + 1` |
| Função | `fn f(x) { return x }` |
| Função com default | `fn greet(name, prefix = "olá") { ... }` |
| Condição | `if ready { ... } else { ... }` |
| Condição que retorna valor | `if ready then a else b` |
| Repetição contada | `repeat 4 as i { ... }` |
| Percorrer lista | `each item in items { ... }` |
| Lista | `[1, 2, 3]` |
| Dicionário | `{ "name": "ana" }` |
| Instância de struct | `Task{ title: "parser" }` |
| Método de tipo | `Task:finish(var self) { ... }` |
| Fall back de falha | `parse(text) or_else fallback` |
| Propagar falha | `parse(text)?` |
| Interpolação | `f"Olá {name}"` |
| Diretiva | `#!test`, `#!satisfies Greeter` |

Os snippets nesta tabela são **formas de referência**, não programas completos independentes. Veja os [exemplos reais](/examples/) para executar cada caso.

Interpolação aceita **uma expressão por placeholder** e não aplica especificadores de formato: `f"{price:.2f}"` é recusado com `AIPO_PARSE_UNEXPECTED_TOKEN` em vez de imprimir o valor sem o formato. Formate o valor antes de interpolar.

## Operadores e expressões

- Aritmética: `+`, `-`, `*`, `/`, `//` (divisão inteira).
- Comparação: `==`, `!=`, `<`, `<=`, `>`, `>=`.
- Lógica: `and`, `or`, `not`.
- Range: `0..10`; slices: `xs[0..3]`.
- Pipeline: `value |> func`.
- Cópia funcional: `instance with { field: value }`.
- Padrões: `enum`, `match`, `when` e guardas.

[Manual de operadores](/manual/operators) · [Enums e padrões](/manual/enums-patterns).

## Sintaxe alvo e pontos de atenção

O arquivo [`SYNTAX.md`](https://github.com/poppyTM/aipo-lang/blob/main/SYNTAX.md) é a referência normativa da sintaxe V1 implementada. As formas `end`, `div`, `self!`, `impl` e `satisfy` foram removidas do parser; `fixed` permanece apenas como forma legada aceita, enquanto campos simples já são imutáveis por padrão.

Os exemplos mantidos no repositório usam blocos `{ }`, `Tipo:metodo`, `var self` e diretivas `#!`. Ao encontrar um arquivo antigo com `impl`, `satisfy`, `end` ou `self!`, trate-o como histórico e confira os testes do parser antes de reutilizá-lo.

**Fonte para verificar:** [fixtures de conformance](https://github.com/poppyTM/aipo-lang/tree/main/docs/conformance/programs), [exemplos reais](/examples/) e [parser Rust](https://github.com/poppyTM/aipo-lang/tree/main/crates/aipo-syntax).

[Manual](/manual/) · [Compatibilidade](/reference/status).
