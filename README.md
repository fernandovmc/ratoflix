# Ratoflix

A lista de filmes e séries do rato e da maeda: o que ver, o que já viram e a nota de cada um, igual nos dois PCs em tempo real.

App de Windows em Rust ([Tauri](https://tauri.app)) com um servidor pequeno em Node. É de uso pessoal: sem código de convite dá para usar só no próprio PC.

## Instalar

Baixe o `Ratoflix-instalador.exe` na [última versão](https://github.com/fernandovmc/ratoflix/releases/latest) e abra. O app não tem assinatura paga, então o Windows avisa: clique em **Mais informações** e em **Executar assim mesmo**.

Na primeira vez, cole o código de convite. As próximas versões chegam pelo botão **Atualizar**, no alto do app.

## Mexer no código

```sh
npm install
npx tauri build            # precisa de TAURI_SIGNING_PRIVATE_KEY para assinar a atualização
cargo test                 # alguns testes usam a internet
cd servidor && npm install && npm run teste
```

Títulos, fotos e notas do IMDb vêm de serviços públicos e pertencem aos seus donos.
