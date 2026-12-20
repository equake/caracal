# Easy4IP/PTCP — reimplementação clean-room experimental

> **Corte:** 2026-12-19. **Escopo:** documentação oficial de produto e referências públicas comunitárias, somente leitura. Nenhum endpoint de serviço P2P, relay ou dispositivo foi contatado; nenhum serial foi enumerado, nenhuma credencial foi testada e nenhum segredo foi extraído ou reutilizado. Foram acessadas apenas páginas documentais e repositórios públicos. `{SN}`, `{token}`, `{salt}` e `{sign}` são marcadores, não valores reais.
>
> **Legenda:** **[O]** documentação oficial; **[R]** README comunitário; **[C]** observação estática de código público; **[I]** inferência ou recomendação deste trabalho. Este documento não é parecer jurídico nem certificação de “clean-room”. Nenhum código-fonte foi copiado ou transliterado para este arquivo.

## Resumo executivo

1. **É possível projetar agora um crate experimental e uma rede falsa**, com perfil, criptografia, relógio, RNG e transportes injetáveis. Isso testa estados, erros, limites e redação de logs, não interoperabilidade real. **[I]**
2. **Direto não significa “sem relay”.** Nas implementações examinadas, `online/relay`, `relay/agent`, `relay/start`, `relay-channel` e uma sessão PTCP com o agent preparam o plano de controle mesmo quando a mídia posteriormente vai diretamente ao dispositivo. No direto, o agent participa da obtenção de `{sign}`; a resposta de `p2p-channel` também fornece os endereços público/LAN necessários. **[R][C]**
3. **Relay de mídia é um ramo separado.** No Rust do `dh-p2p`, o modo experimental retorna depois de enviar SYNC ao agent e consumir um único datagrama, cujo tipo não é validado; não executa a obtenção de `{sign}`, hole punching ou autenticação PTCP direta. Em seguida, há um loop concorrente experimental. Isso **não comprova handshake relay completo, tolerância a qualquer ordenação ou RTP confiável**. O `blackjid` não implementa relay de mídia. **[C]**
4. **Login real compatível com perfis autenticados está bloqueado.** B depende de identidade de aplicativo e material criptográfico; D documenta `info` e salt, mas esse fluxo está pendente no Rust examinado. A semântica PTCP também não tem especificação oficial. Não se deve recuperar ou reutilizar materiais de aplicativos. **[R][C][I]**
5. **A implementação deve falhar fechado.** Perfis e dialetos não devem ser autodetectados por tentativa; toda resposta de autorização deve ser validada; rejeição de autenticação, resultado de autenticação desconhecido e `DeviceBusy` encerram tentativas automáticas e proíbem fallback de transporte. **[I]**

## 1. Fontes, proveniência e regras clean-room

| Referência | Uso permitido neste mapa | Limitação |
|---|---|---|
| **B — `blackjid/dahua-p2p`, commit `345f724f2b95f549f4725195c7d516e7b508c6aa`, MIT** | Sequência direta, papéis dos sockets, DH-HTTP, PTCP, BIND/realms, contadores e timeouts observados em README e código. **[R][C]** | Projeto jovem; relay de mídia deliberadamente ausente; várias respostas têm status ignorado; medidas de perda são do autor, não validação independente. |
| **D — `khoanguyen-3fc/dh-p2p`, commit `9158ed08b74cdd153ae5dfe40bf13b247b573ffc`, MIT** | Comparação do fluxo direto e do modo relay experimental no Rust; formatos DH/PTCP; diferenças entre README, Python e Rust. **[R][C]** | PoC. No Rust examinado, `info` está pendente/comentado e autenticação de criação de canal é reportada como não suportada. O relay consome um datagrama sem validar seu tipo e tem lacunas de timeout/DISC/realms. |
| **O — Easy4IP, DoLynk Developer, Guardian/iSIC e termos Dahua** | Confirmar existência de P2P/nuvem, rota oficial de integração, preferência por conexão direta, relay indireto e risco de bloqueio por senhas repetidas. **[O]** | Não publicam a gramática DH-HTTP/PTCP, a matriz de autenticação por firmware ou uma API Easy4IP anônima. |
| **`dh-fwd` e notas anteriores** | Somente registrar hipóteses de divergência, especialmente semântica de comandos PTCP. | A própria análise pública avisa ser gerada por IA; não é base para escolher um dialeto. |
| **`ludufre/dahua-p2p`** | Não usado para derivar o fluxo desta nota. | Conflito entre declaração MIT e restrição de uso; projeto excluído do clean-room e de qualquer cópia. |

Regras adotadas **[I]**:

- Ler código somente para comportamento; não reproduzir expressões, estrutura de funções, constantes secretas, fórmulas de derivação, chaves/IVs, identidades WSSE, seriais, salts, tokens ou capturas.
- Manter fatos de README, observações de código e inferências separados. Um comentário de autor não é teste nem especificação.
- Se alguma expressão de B ou D for reutilizada futuramente, a licença MIT exige atribuição e aviso de licença; a licença do código **não** concede identidade de aplicativo, credencial ou direito de uso do serviço.
- Para clean-room estrito, a implementação deve partir destas notas e de especificação pública, passar por revisão de similitude e não consultar as implementações comunitárias durante a escrita. Ler o código e depois reescrevê-lo de memória não seria clean-room adequado.
- Perfis `Easy4IP`, `DoLynk/DMSS`, `Guardian/Intelbras Cloud` e `Mibo` permanecem distintos. Não há prova de equivalência de contas, região, QR, criptografia ou dialeto. **[O][I]**

## 2. Fronteiras de identidade e autenticação

| Camada | Material lógico | Fronteira e erro recomendado |
|---|---|---|
| Identificador do dispositivo | `{SN}` | Dado sensível, não senha nem prova de propriedade; `Debug`/logs redigidos. Não criar um erro `UnknownSerial` separado de `Offline`, para não oferecer oráculo de enumeração. **[I]** |
| Aplicativo perante a nuvem | Identidade WSSE/aplicativo, nonce e data | `RequestSigner` injetável. Sem credencial oficialmente emitida, a implementação real fica `Unsupported`; não recuperar identidade de SmartPSS/DMSS/outros aplicativos. **[C][I]** |
| Informação do dispositivo | Blob `Info` e codec criptográfico | `InfoDecoder` injetável. Chave/IV fixos mencionados comunitariamente não são reproduzidos; falha de decifragem não pode degradar silenciosamente o perfil. **[R][C][I]** |
| Canal P2P/relay | Credencial do dispositivo, `{salt}`, nonces, endereços protegidos e assinaturas | `ChannelAuthRequired` quando ausente ou exigida; recomenda-se separar `ChannelAuthRejected` quando a autenticação for explicitamente recusada. Nunca confundir com login RTSP. **[R][C][I]** |
| Sessão PTCP/relay | `{token}`, `{sign}`, cookies, identificadores de transação e realm | Efêmeros, redigidos e associados a uma geração de túnel; nunca persistidos junto com senhas. **[C][I]** |
| Serviço no dispositivo | Login HTTP Digest/Basic, RTSP Digest ou protocolo privado | Depois do realm aberto, rejeição vira `DeviceAuth`; túnel estabelecido não prova autorização para vídeo. **[O][C][I]** |
| Rota | Direta ou relay, plano de controle e plano de dados | Expor telemetria `Direct`/`RelayUdp`/`RelayTcp`; não presumir criptografia ponta a ponta nem transparência do relay. **[O][I]** |

Uma senha vazia deve ser diferente de credencial ausente: usar `Option` ou um provedor de segredos, e não strings vazias como sentinela. B ativa autenticação de canal somente com usuário, senha e material por dispositivo presentes; isso não deve ser copiado como regra universal. **[C][I]**

## 3. Fluxo comportamental mínimo observado

### 3.1 Sinalização comum

A tabela é a **união comportamental das referências**, não uma sequência oficial garantida. “Obrigatório” significa necessário no fluxo comunitário examinado, não em todo firmware. A ordem exata depende do perfil: `online/relay` aparece depois de probe/info em B e no README de D, mas antes do probe no Rust de D. **[C][I]**

| # | Operação e destino lógico | Entradas/saídas lógicas | Observações e falha segura |
|---:|---|---|---|
| 1 | `DHGET /probe/p2psrv` → servidor principal | Descoberta da infraestrutura | B lê, mas ignora o conteúdo; D usa a sequência para localizar serviços. Não presumir um esquema universal. **[C]** |
| 2 | `DHGET /online/p2psrv/{SN}` → principal | Endpoint do servidor P2P associado ao dispositivo | Ausência pode ser mapeada a `Offline` apenas segundo o perfil; um timeout continua sendo `Timeout`. **[C][I]** |
| 3 | `DHGET /probe/device/{SN}` → servidor P2P | Estado on-line | B ignora o conteúdo; portanto, a matriz real de `Offline` não está comprovada. **[C]** |
| 4 | `DHGET /info/device/{SN}` → servidor P2P | Versão e `Info` criptografado; portas e `{salt}` quando decifrado | Pode ser vazio em variante legada descrita por D. O pedido está pendente/comentado no Rust D. Em B, falha de decifragem cai para porta padrão/sem salt; Caracal deve, em vez disso, falhar fechado. **[R][C][I]** |
| 5 | `DHGET /online/relay` → principal | Endpoint do servidor de relay | Existe no código de B e D, embora omitido da tabela de handshake do README de B; sua posição relativa varia entre README e código. **[R][C]** |
| 6 | `DHPOST /device/{SN}/p2p-channel` → principal, pelo socket do dispositivo | ID do cliente, endpoint UDP local, versão, indicador de endereçamento criptografado e autenticação condicional | A requisição é assíncrona; as respostas intermediária e final podem chegar depois. A resposta final fornece endereços público/LAN e, condicionalmente, nonce de resposta. **[C]** |
| 7 | `DHGET /relay/agent` → relay | Endpoint do agent e `{token}` opaco | Ambos obrigatórios no fluxo examinado; token nunca registrado em logs. **[C]** |
| 8 | `/relay/start/{token}` → agent | Início da sessão e papel/tipo do cliente | README e código divergem sobre método semelhante a GET/POST e corpo. Toda resposta deve ter o status validado em Caracal. **[R][C][I]** |
| 9 | Consumir a resposta final de `p2p-channel` | Endereços público/LAN e nonce de resposta | Pode haver sobreposição com as etapas 7–8; não transformar em espera sequencial rígida. Nonce correlaciona a decifragem do endereço LAN e a autenticação de `relay-channel` em B. **[C]** |
| 10 | `DHPOST /device/{SN}/relay-channel` → principal | ID do dispositivo, endereço do agent e autenticação associada | B não lê/valida a resposta; D a envia e aguarda notificação NAT. Caracal deve validar a confirmação exigida pelo perfil, sem presumir autorização apenas pelo envio. **[C][I]** |
| 11 | Notificação NAT e PTCP SYNC → agent | Sessão com o agent | B lê/descarta informação NAT antes do SYNC; D aguarda a notificação e depois envia SYNC. No relay de D, lê-se um datagrama sem conferir se é SYNC. **[C]** |
| 12 | Pedido/resposta de `{sign}` → agent | Material efêmero para autenticação direta | **Somente direto** nos fluxos B e D; não é mídia de relay. **[C]** |
| 13 | Hole punching semelhante a STUN → endereços público e LAN do dispositivo | Cookie/transação e seleção do endereço que respondeu | **Somente direto.** B tem divergência entre README e código sobre tentar os endereços público e LAN simultaneamente em cada tentativa. O IP **e** a porta de origem devem ser validados. **[R][C][I]** |
| 14 | Nova sessão PTCP, SYNC e autenticação → dispositivo | `{sign}` e sequência lógica `0x19 → 0x1a → 0x1b` | **Somente direto.** Não declarar sucesso se uma confirmação exigida pelo perfil expirar ou for inválida. **[C][I]** |
| 15 | BIND de realm → porta HTTP/RTSP/privada remota | Realm, porta e campo de endereço conforme o dialeto | Aguarda `CONN`; dados usam o mesmo realm; `DISC` encerra. HTTP é transporte genérico plausível, mas não validado pelas referências. **[C][I]** |
| 16 | Login do serviço dentro do realm | DESCRIBE/SETUP/PLAY RTSP ou requisição HTTP | Autenticação separada do canal; rejeição vira `DeviceAuth` e termina sem fallback. **[O][C][I]** |

**Validações que as referências não fazem e Caracal não deve repetir [I]:** conteúdo das respostas de descoberta/sondagem ignorado, `relay/start` sem validação de status, `relay-channel` sem validação de resposta, SYNC de relay sem validação de tipo, decifragem de `info` com fallback silencioso, confirmação final direta opcional e realms desconhecidos/DISC remoto causando pânico ou sendo ignorados.

### 3.2 Direto versus relay

| Etapa | Mídia direta em B e D | Relay experimental em D | Relay em B |
|---|---|---|---|
| Descoberta, consulta de disponibilidade, sonda e `p2p-channel` | Presentes no fluxo examinado; a sonda não valida o estado em B | Mesma preparação comum | Não implementado |
| `info` | B tenta e usa quando decifra; no Rust D está pendente/comentado | Não comprovado como executado no Rust D | Não implementado |
| `online/relay`, agent/start e `relay-channel` | **Necessários no plano de controle** | **Necessários** | Não implementado |
| SYNC com o agent | Necessário para obter `{sign}` | Envio de SYNC e consumo de um datagrama não validado; o ramo experimental retorna depois disso | Não implementado |
| Pedido de `{sign}` | Necessário | Pulado no ramo relay do Rust | Não implementado |
| Hole punching e autenticação PTCP com o dispositivo | Necessários | Pulados no ramo relay do Rust | Não implementado |
| Socket que carrega a mídia | Socket do dispositivo, com a mesma porta local usada desde `p2p-channel` | Socket/sessão do agent após o retorno experimental | Não implementado |
| Robustez comprovada | Direto com limitações de perda/novas tentativas | Apenas loop concorrente experimental; ordenação arbitrária e RTP confiável não comprovados | Ausente |

`info` só é imprescindível quando o perfil precisa obter as portas ou o salt dessa resposta; não deve ser marcado como universalmente executado.

O comentário público recente de D diz que o agent pode enviar SYN, heartbeat, payload e status espontaneamente e em qualquer ordem. O código confirma concorrência **depois** do handshake, mas não confirma tratamento correto de todas as intercalações durante o handshake, BIND, CONN, a transferência de dados e DISC. Portanto, a frase segura é: **“retorno intencional após SYNC e consumo de um datagrama não validado, seguido de um loop concorrente experimental”**, não “relay completo tolerante a qualquer ordem”. **[C][I]**

### 3.3 Papéis de socket e invariantes

| Referência | Papéis observados | Invariante que deve virar teste |
|---|---|---|
| B | Três sockets: principal, sinalização/agente e dispositivo | O socket do dispositivo preserva IP/porta local de `p2p-channel` até hole punching, handshake e mídia; sinalização preserva a porta ao mudar de destino; CSeq é por socket e continua ao trocar o peer. **[C]** |
| D | Dois sockets: nuvem/direto e sonda/relay/agent | No direto, o primeiro socket é reutilizado com o dispositivo; no relay, `relay-channel`, agent e SYNC compartilham o segundo. Não presumir uma porta única para todo o processo. **[C]** |

O perfil deve declarar o plano de sockets e seu tempo de vida. Trocar o destino de um socket UDP conectado não pode ser implementado como fechar e abrir outro socket com porta efêmera diferente. Endereços anunciados, IPv4/IPv6 e comportamento NAT permanecem específicos de perfil; o uso de loopback como endereço anunciado em B não é evidência de interoperabilidade geral. **[C][I]**

### 3.4 Formatos e campos lógicos

#### DH-HTTP e `info`

- **[C]** DH-HTTP é sintaxe HTTP/1.1 transportada em **UDP**, não HTTP sobre TCP: métodos semelhantes a GET/POST (`DHGET`/`DHPOST`), caminho, `CSeq`, autenticação da aplicação com nonce/data e corpo estruturado opcional. As respostas têm linha de status, cabeçalhos e corpo; `p2p-channel` pode ter resposta intermediária e final.
- **[C]** O analisador deve correlacionar CSeq e resposta, validar peer e status, limitar o tamanho do cabeçalho e do corpo e aceitar somente as variantes de quebra de linha declaradas pelo perfil. Não registrar Authorization, nonce, data assinada ou corpo sensível.
- **[R]** `info` é XML com versão e elemento `Info`; o conteúdo decifrado é descrito como JSON com `httpport`, `rtspport`, `privport`, `tlsprivport` e `randsalt` opcional. `Info` vazio é uma variante sem salt documentada, não confirmada no Rust examinado.
- **[I]** `{salt}` é material sensível de autenticação, não um valor para dados de teste com material real ou para logs. Testes usam um codec sintético e chaves sintéticas criadas em tempo de execução.

Campos lógicos de canal/relay observados **[C]**, sem reproduzir XML ou valores: ID aleatório do cliente, versão, endpoint local e indicador de criptografia; autenticação condicional e `{salt}`; resposta intermediária/final; endereços público/LAN; nonce de resposta; endpoint do relay/agent; `{token}`; papel do cliente; endereço do agent em `relay-channel`; notificação NAT; `{sign}`; cookie/transação no hole punching.

#### PTCP

Os dois códigos examinados usam **big-endian** nos inteiros de 32 bits do cabeçalho e no comprimento de 24 bits; isso continua sendo uma observação comunitária, não uma especificação oficial. **[C]**

| Parte | Campos/tamanho | Semântica e cautelas |
|---|---|---|
| Cabeçalho fixo | 24 bytes: `magic` de 4 bytes; `sent`, `recv`, `pid`, `lmid` e `rmid`, cada um de 4 bytes | `sent`/`recv` contam somente o **corpo lógico serializado**, não os 24 bytes do cabeçalho. Em B, payload soma 12+N, não somente N. Especificamente no cabeçalho de envio de B, é carregado o total acumulado **anterior**, e o corpo corrente é somado depois; analisadores permissivos podem usar uma contagem de tamanho normalizado. Esse é um comportamento de B, não uma regra universal. PID tem ciclo e não é globalmente único; LMID/RMID exigem política de ordem/janela. **[C]** |
| Corpo vazio | Zero bytes | Usado na prática como ACK/resposta genérica, mas não especificado formalmente; não presumir que todo pacote vazio tenha essa semântica em todo perfil. **[R][C][I]** |
| SYNC `0x00` | Quatro bytes fixos; exceção ao diagrama genérico | Não tem realm, preenchimento ou dados no layout canônico de B. O nome SYN/SYNC também varia entre fontes. **[R][C]** |
| Payload `0x10` | 12+N: tipo, comprimento de 24 bits, realm, preenchimento e N bytes | O comprimento é N e exclui os 12 bytes anteriores; dados somente depois de `CONN` no estado de realm proposto. **[C][I]** |
| BIND `0x11` | B emite 20 bytes: cabeçalho lógico, realm, reservados, porta de 4 bytes e IPv4 extra de 4 bytes; comprimento declarado cobre porta e IPv4 | D também observa uma palavra extra semelhante a endereço. Analisadores aceitam variantes com ou sem o campo final; o layout e a semântica devem ser versionados, não deduzidos do diagrama simplificado. **[C]** |
| Status `0x12` | 12+N: tipo, comprimento, realm, preenchimento e `CONN`/`DISC` | O tratamento de comprimento e preenchimento é mais permissivo em B do que na emissão; Caracal deve definir aceitação ou rejeição por perfil. **[C][I]** |
| Heartbeat `0x13` | 12 bytes, realm zero, sem dados | Envio periódico não equivale a um detector de peer morto; o monitoramento de atividade de entrada e o de saída são independentes. **[C][I]** |
| Comandos `0x17`–`0x1b` | Em B, corpos brutos; em D, tratados como opacos; exceções ao layout genérico | B usa `0x17` para obter `{sign}` e `0x19`–`0x1b` no direto; D documenta parte como autenticação e deixa `0x17`/`0x18` sem semântica completa. A análise de `dh-fwd` apresenta uma interpretação conflitante; isso bloqueia a escolha automática e mantém a divergência de semântica. **[R][C][I]** |

**Fragmentação e confiabilidade [C][I]:**

- B divide cada escrita em payloads de até **1280 bytes**, sem indicador, índice, deslocamento, tamanho total ou marcador de último fragmento. É política de escrita, não limite comprovado do analisador ou requisito oficial.
- Não há remontagem por metadados de fragmento, reordenação ou retransmissão de mídia em B; os bytes são expostos na ordem de chegada. D também não fornece ARQ completo. PID/LMID identificam pacotes, não fragmentos.
- A serialização do contador junto com a escrita em B preserva a ordem LMID de envio; isso não garante ordem de chegada UDP. A alegada ausência de perda em uma medição direta não justifica remover retransmissão de outros perfis.
- Consequentemente, a API pode prometer um `AsyncRead + AsyncWrite` somente quando o perfil impedir lacunas ou implementar confiabilidade comprovada. Caso contrário, deve reportar `Unsupported`/perda, nunca fingir um fluxo TCP confiável.

### 3.5 Máquina de estados recomendada

**Sessão comum [I]:**

`ProfileValidated → Discovering → Located → {DeviceProbing, InfoResolved, RelayDiscovery} → ChannelRequested ↔ AgentPreparing → ChannelAndRelayAuthorized → AgentSyncSent`

Dentro das chaves, `DeviceProbing` precede `InfoResolved`; `RelayDiscovery` pode ocorrer antes da sonda ou entre sonda e `InfoResolved`, conforme o perfil. `ChannelRequested ↔ AgentPreparing` representa trabalho concorrente: a resposta final de `p2p-channel` pode chegar durante agent/start. Não há transição para autorizado sem validar os status exigidos pelo perfil. `AgentSyncSent` registra somente o envio de SYNC, não uma sincronização ou autorização comprovada.

**Ramo direto [I], baseado em B/D:**

`AgentSyncSent → AgentSynchronized → SignRequested → SignReceived → Punching → DeviceSync → DeviceAuthenticating → DirectReady`

**Ramo relay [I], limitado ao PoC D:**

`AgentSyncSent → DatagramConsumed → RelayReadyExperimental`

No PoC D, `DatagramConsumed` representa o consumo de um único datagrama cujo tipo não é validado, e o ramo experimental retorna nesse ponto. Na implementação proposta, porém, não se avança para `AgentSynchronized` ou `RelayReadyExperimental` apenas pelo envio de SYNC ou pelo consumo de um datagrama: é obrigatório validar tipo, origem, contexto e autorização exigidos pelo perfil. Um datagrama inválido resulta em `Protocol`; se a espera expirar, o resultado é `Timeout`.

Esse último estado não deve ser apresentado como handshake completo do protocolo. Um perfil relay real precisa especificar SYNC espontâneo, heartbeat, payload/status fora de ordem, ACK, timeout e os critérios de conclusão do handshake.

**Realm [I]:**

`Allocated → BindSent → Open → Draining/Closed`; `DISC` local ou remoto leva a `Closed`.

- Nenhum payload é enviado ao dispositivo antes de `CONN`; a contrapressão é aplicada e o buffer é limitado.
- Payload, `CONN` ou `DISC` duplicado, antecipado, tardio ou para realm desconhecido segue política explícita e nunca causa pânico.
- Heartbeat e controle comum não ficam bloqueados atrás de uma espera de realm.

**Serviço [I]:**

`RealmOpen → ServiceChallenge → ServiceAuthenticating → ServiceReady`.

Rejeição leva a estado terminal de autenticação. Um desafio Digest explicitamente `stale` pode permitir uma nova tentativa **no mesmo serviço**, com limite de uma; senha errada não recebe esse tratamento.

**Demultiplexação [I]:** desde o primeiro datagrama, um único leitor deve distribuir pacotes por tipo/contexto. Esperas por SYNC, `{sign}` ou `CONN` não podem presumir que “o próximo datagrama” seja a resposta. Leitura/escrita concorrentes e atualização serializada de contadores são necessárias para o comportamento assíncrono alegado no relay.

## 4. Divergências que bloqueiam uma implementação segura/interoperável

| Divergência/lacuna | Por que bloqueia | Conduta até resolver |
|---|---|---|
| Não foi localizada uma especificação oficial atual de DH-HTTP, Easy4IP/PTCP, QR ou matriz de autenticação | README/código comunitário não é contrato estável por modelo/firmware/região | Somente perfil experimental e ambiente falso; capacidade real `Unsupported`. **[O][I]** |
| Identidade WSSE e chave/IV de `info` recuperados por terceiros | São exatamente os materiais que este trabalho proíbe reutilizar | `RequestSigner`/`InfoDecoder` somente injetáveis; login real em perfis que exigem esses materiais bloqueado. **[R][C][I]** |
| B usa três sockets; D usa dois | Uma implementação com porta única pode quebrar NAT/correlação | `SocketPlan` explícito por perfil e testes de porta/CSeq. **[C][I]** |
| `info` e autenticação de canal implementados em B, mas pendentes/não suportados no Rust D | Não há segunda validação independente da matriz de salt/firmware | Não inferir suporte por “firmware recente”; falha de codec é erro, não fallback. **[C][I]** |
| O README omite `online/relay`/NAT; a posição de `online/relay`, o método de `relay/start` e as tentativas para endereços público/LAN divergem do código | Seguir somente o README produz máquina de estados errada | Versionar sequência por perfil; validar toda resposta. **[R][C][I]** |
| O layout PTCP genérico tem exceções; BIND tem campo extra e os analisadores são mais permissivos | Codec único pode aceitar pacote inválido ou emitir layout errado | Codec versionado, vetores sintéticos separados e rejeição de variante desconhecida. **[C][I]** |
| Há conflito entre projetos sobre a semântica de `0x17`–`0x1b` | Pode enviar comando errado durante autenticação | Comandos desconhecidos ficam opacos; handshake real bloqueado até uma especificação ou captura autorizada e sanitizada. **[R][C][I]** |
| Fragmentação, ACK, retransmissão, reordenação e comportamento na virada dos contadores não são uniformes | UDP pode silenciosamente corromper o fluxo de bytes | Não prometer um fluxo confiável; ARQ somente com perfil comprovado. **[C][I]** |
| Relay D retorna após um datagrama não validado; comentário alega qualquer ordem, mas o código tem lacunas | SYNC sozinho não prova autorização nem handshake completo | Relay real bloqueado; ambiente falso testa intercalações sem alegar compatibilidade. **[C][I]** |
| As respostas de relay/canal às vezes não são validadas; uma falha criptográfica pode causar fallback | Pode fingir sucesso ou repetir login após falha de autenticação | Adotar falha fechada; toda autorização e todo resultado de autenticação são explícitos. **[C][I]** |
| Não há especificação oficial dos códigos reais de `Offline`, `DeviceBusy`, 401/403 nem do limite de relay | O mapeamento por status genérico pode ocultar falhas de autenticação ou causar uma tempestade de novas tentativas | Mapear somente indicadores conhecidos no perfil; timeout não deve ser convertido em `Offline` ou `DeviceBusy`. **[I]** |
| Não são validados: HTTP sobre realm, porta HTTP aprendida, múltiplos realms e portas simultâneas, IPv6 e E2EE | Túnel genérico não prova esses recursos | Começar com um realm RTSP TCP; demais capacidades `None`/`Unsupported`. **[C][I]** |
| Easy4IP, DoLynk/DMSS, Guardian e Mibo podem usar contas/dialetos diferentes | Reutilizar perfil pode contatar infraestrutura errada ou conta errada | Seleção explícita; nenhum fallback entre perfis de nuvem. **[O][I]** |

## 5. Proposta de `crates/dahua-cloud`

Crate de protocolo independente de `nvr-device`, como `nvr-dahua`; quem expõe o contrato neutro continua sendo `driver-dahua`. `core`, `media` e `ui` não devem conhecer DH-HTTP, PTCP, realms ou perfis Dahua. **[I]**

| Módulo | Responsabilidade proposta |
|---|---|
| `lib.rs` | Tipos públicos de conexão, `RoutePolicy`, resultado e composição; nenhuma identidade ou endpoint real embutido. |
| `error.rs` | Erros tipados, estágio e classificação de novas tentativas; Display/Debug sem serial, salt, token, nonce, Authorization ou corpo bruto. |
| `profile.rs` | ID e versão, capacidades, `SocketPlan`, codec PTCP, política de novas tentativas/MTU, requisitos de autenticação e materiais obrigatórios. Perfil desconhecido falha antes de I/O; nenhum dialeto é tentado para “descobrir” o perfil. |
| `types.rs` | `{SN}` sensível, credenciais separadas por camada, endpoints, portas de serviço, `DeviceInfo`, `RouteTelemetry`, limites e geração do túnel. |
| `runtime.rs` | Relógio e prazos limite, RNG/nonces e agendamento injetáveis; testes determinísticos sem esperas em tempo real. |
| `transport.rs` | Abstração de datagrama com `local_addr`, troca de peer sem nova vinculação, `send_to`/`recv_from` e origem; fábrica de fluxos `AsyncRead + AsyncWrite`. Os transportes real e falso são substituíveis. |
| `dhhttp.rs` | Codec comportamental de DH-HTTP sobre UDP, CSeq por socket, status intermediário/final, limites e correlação; não contém identidade WSSE. |
| `signing.rs` | Trait de assinatura da aplicação e provedor de segredos; implementação real ausente até que haja credenciais e especificações oficiais. |
| `directory.rs` | `CloudDirectory`: sonda, consultas de disponibilidade, informações do dispositivo, relay e objetos tipados; mapeia `Offline` somente com evidência explícita. |
| `info.rs` | Análise de XML/JSON, `DeviceInfo` e portas validadas. |
| `channel.rs` | `ChannelNegotiator`: p2p-channel assíncrono, resposta final, relay-channel, autenticação de canal e invariantes de socket; distingue canal de serviço. |
| `relay.rs` | Agent/start/token/NAT/SYNC; separa `ControlPlane` de `DataPlane` e não reutiliza o ramo direto como se fosse relay. |
| `crypto.rs` | Traits `InfoDecoder`, `ChannelAuthenticator` e proteção de endereços; somente implementações sintéticas nos testes até material legítimo. |
| `ptcp/codec.rs` | Layout versionado, big-endian quando declarado, tipos conhecidos e `Unknown` opaco; valida tamanhos, preenchimento e variantes sem pânico. |
| `ptcp/session.rs` | SYNC, handshake direto, contadores, PID/LMID/RMID, heartbeat, monitoramento de atividade nos dois sentidos e política de confiabilidade do perfil. |
| `ptcp/realm.rs` | BIND/CONN/DISC, isolamento por realm, contrapressão, fechamento unilateral e fluxo de bytes; nenhum dado antes de CONN. |
| `tunnel.rs` | Single-flight por dispositivo/perfil, `open_realm(port)`, telemetria de rota, retirada do túnel sem sobreposição e reconexão explícita. |
| `service.rs` | Conectores HTTP/RTSP injetáveis e classificador `DeviceAuth`; não duplica Digest/RTSP, que permanecem em `nvr-dahua`. |
| `tests/support` | Nuvem, agent, dispositivo e rede falsos **independentes do codec do cliente**, somente em `cfg(test)`, com endereços em memória/loopback e segredos sintéticos. |

### Integração com o código atual, somente em trabalho futuro

- [`crates/dahua/src/http.rs`](../../crates/dahua/src/http.rs#L364-L428) abre `TcpStream` internamente; [`crates/dahua/src/rtsp.rs`](../../crates/dahua/src/rtsp.rs#L53-L80) faz o mesmo e sua `Conn` é concreta em `TcpStream` (`rtsp.rs:371-374`). Será necessário extrair conectores genéricos antes de reutilizar CGI/RTSP sobre realms.
- Um proxy loopback só é alternativa se preservar Host, URI de Digest, redirecionamentos, cookies, SNI/verificação TLS e RTP intercalado; nunca expor em `0.0.0.0`. A opção preferível é a injeção direta do fluxo. **[I]**
- [`crates/driver-dahua/src/lib.rs`](../../crates/driver-dahua/src/lib.rs#L41-L74) hoje rejeita host vazio e não seleciona nuvem. A integração deve ser explícita e atrás de uma opção experimental desligada; `Endpoint.cloud` atual não comporta perfil/região/rota/materiais sem evolução versionada. **[C][I]**
- `nvr-device` já tem `Auth`, `NotInCloud`, `Timeout` e `Unsupported`, mas não preserva todas as fronteiras pedidas. Os erros detalhados ficam no crate de nuvem até que um mapeamento neutro seja deliberadamente projetado; não os achatar silenciosamente em I/O. **[C][I]**
- Reutilizar de `xmcloud` somente padrões de rota/fluxo/rede falsa, nunca XMIP, servidores, mensagens ou temporizadores XMEye. Seguir o princípio de [`tools/dahua-sim`](../../tools/dahua-sim/src/lib.rs#L1-L5): a implementação falsa utiliza seu próprio enquadramento, para que um bug não se cancele. **[I]**

## 6. Erros, fallback e timeouts

### 6.1 Semântica mínima dos erros

| Erro | Quando usar | Novas tentativas/fallback |
|---|---|---|
| `UnknownCloudProfile` | ID/versão desconhecido ou combinação de capacidades inexistente; detectado antes da rede | Nenhum I/O; corrigir configuração. |
| `Offline` | Resposta explícita do diretório/sonda indica indisponibilidade | Terminal; propositalmente ambíguo entre não registrado e offline. Timeout não é Offline. |
| `ChannelAuthRequired` | Perfil/dispositivo exige autenticação de canal e o material está ausente, ou há desafio explícito | Terminal até o usuário fornecer material legítimo; não tentar RTSP/outra rota. |
| `ChannelAuthRejected` **(recomendado adicional)** | Credencial/material de canal foi apresentado e explicitamente recusado | Terminal; nunca usar fallback. Se não houver variante separada, `ChannelAuthRequired` precisa carregar `Missing` versus `Rejected`. |
| `DeviceAuth` | HTTP/RTSP/privado rejeita o login **depois** do túnel/realm | Terminal; não tentar canal, relay, HTTP↔RTSP↔RPC2 ou outro perfil. |
| `DeviceBusy` | Limite explícito de sessões do dispositivo, segundo perfil | Sem nova tentativa imediata; não inferir de timeout/503 genérico. Limite local de realm e capacidade do relay devem ter erros próprios. |
| `Timeout { stage }` | Prazo limite de descoberta, canal, SYNC, `{sign}`, punch, autenticação, BIND, serviço ou mídia | Se uma requisição de autenticação já foi enviada, o resultado é desconhecido: proibir nova tentativa automática mesmo sem resposta. |
| `ConnectionLost` **(recomendado)** | O túnel antes estabelecido degradou ou foi retirado | Não chamar de Offline; reconexão somente com política explícita e sem histórico de falha de autenticação. |
| `Protocol { stage }` | Enquadramento, status, origem, comando ou variante inválida | Não adivinhar nem tentar outro dialeto; mensagem contém somente campo/estágio sanitizado. |
| `Unsupported` | Relay, HTTP simultâneo, IPv6, múltiplos realms ou criptografia real ainda não implementados | Reportar honestamente; não simular sucesso. |
| `Forbidden` | Autenticado, mas sem permissão | Terminal; não confundir automaticamente com senha errada. |
| `Io` | Falha de transporte antes de uma resposta de autenticação | Fallback somente se a política explícita permitir e nenhuma autenticação estiver em curso. |

### 6.2 Regra de proibição de fallback

1. **Qualquer rejeição de autenticação** — aplicativo de nuvem, canal, PTCP, HTTP, RTSP ou privado — é terminal para aquela operação. Não tentar outro transporte, rota, perfil ou credencial. **[O][I]**
2. **Timeout depois de enviar material de autenticação** também bloqueia nova tentativa automática: o peer pode ter processado a requisição e a resposta pode ter sido perdida. **[I]**
3. `Offline`, `DeviceBusy`, `Forbidden`, comando desconhecido e variante de perfil desconhecida não provocam fallback. **[I]**
4. Somente erro de rede/protocolo **antes de qualquer autenticação**, em operação idempotente e com política explícita, pode permitir outra rota. O padrão experimental é **nenhum fallback automático direto↔relay e nenhuma tentativa entre dialetos**. **[I]**
5. Digest `stale` permite no máximo uma nova tentativa no mesmo serviço; não é fallback. BIND e hole punching começam com uma tentativa; qualquer aumento exige justificativa no perfil e continua proibido após autenticação. **[I]**
6. Haverá single-flight por dispositivo/perfil: chamadas concorrentes compartilham a negociação ou aguardam o mesmo túnel, em vez de criar túneis concorrentes que possam causar o próprio `DeviceBusy`. **[I]**

### 6.3 Timeouts e ciclo de vida

- B usa timeouts por leitura e várias tentativas, não um prazo limite global único; D deixou esperas pelo agent sem timeout e não implementa monitoramento de atividade completo. **Nenhum número comunitário deve virar requisito de protocolo.** **[C][I]**
- `Timeouts` deve ter orçamentos separados para cada transação DH, resposta final de canal, agent/start, NAT, SYNC, `{sign}`, punch, autenticação direta, BIND/CONN, resposta HTTP/RTSP e mídia ociosa, além de um **prazo limite global de conexão**. **[I]**
- O heartbeat tem três sinais independentes: intervalo de envio, ausência de pacotes de entrada e estagnação da saída ou de ACKs. Pacotes de entrada podem ocultar que o peer parou de consumir a saída; monitorar os dois sentidos. **[C][I]**
- Padrão experimental: uma tentativa por estágio, sem repetições automáticas e no máximo um realm até a validação. Valores de produção ficam no perfil documentado; testes usam relógio falso e avançam o tempo além de cada prazo limite. **[I]**
- Cancelamento fecha sockets/realms e libera single-flight. Respostas tardias carregam a geração e não podem contaminar um túnel novo. Um túnel `Retired` não aceita novos realms nem inicia um concorrente silenciosamente. **[I]**

## 7. Testes com rede falsa e entradas sintéticas

Todos os dados de teste devem ser criados para cada teste; é proibido usar capturas, seriais, salts, tokens ou identidades reais. O transporte padrão dos testes é em memória; loopback `127.0.0.1` é opcional e qualquer destino externo/DNS é rejeitado pela implementação falsa. **[I]**

| Grupo | Casos obrigatórios |
|---|---|
| Perfil e DH-HTTP | Perfil desconhecido não emite pacote; CRLF/LF conforme perfil; CSeq por socket após trocar peer; status intermediário/final/erro; XML ausente/parcial; campos obrigatórios; endereços/portas inválidos; corpo acima do limite; resposta de origem inesperada; nenhum pânico em testes de fuzz. |
| `info` e criptografia | `Info` vazio e preenchido sinteticamente; JSON com ou sem salt; portas ausentes/zero/inválidas; Base64/XML/JSON malformados; codec falhando; prova de que uma falha criptográfica **não** cai para porta padrão ou sem autenticação; logs não contêm salt/chave. |
| Ordem e sockets | Resposta de `p2p-channel` atrasada, intermediária ou final durante agent/start; `online/relay` antes ou depois da sonda conforme o perfil; planos sintéticos de três e dois sockets; mesma porta por papel após mudança de destino; CSeq contínuo; nova vinculação detectada como erro; identificador do cliente e nonce correlacionados. |
| Direto | A implementação falsa exige agent/`{sign}` antes do handshake do dispositivo; endereços público/LAN e origem errada; ausência ou invalidade de SYNC/autenticação; mídia vai somente ao dispositivo e nenhum payload de mídia ao agent; confirmação final expirada não declara sucesso. |
| Relay experimental | A implementação falsa retorna após SYNC e consumo de um datagrama não validado, sem `{sign}`/punch direto; mídia vai ao agent; SYNC/heartbeat/payload/status antecipados, duplicados e fora de ordem durante e após handshake; demultiplexador não bloqueia heartbeat atrás de CONN; teste não é apresentado como prova de interoperabilidade. |
| Autenticação e proibição de fallback | `ChannelAuthRequired` sem material; canal 401/403 sintético; senha vazia versus ausente; `DeviceAuth` RTSP e HTTP separados; contadores provam zero requisições a relay/direto/HTTP/RPC2 após rejeição; requisição de autenticação com resposta perdida não é reenviada; `stale` permite só uma nova tentativa no mesmo serviço. |
| `Offline`/`DeviceBusy` | Resposta explícita de indisponibilidade versus timeout; serial desconhecido e dispositivo offline usam o mesmo erro público; `DeviceBusy` e relay ocupado não causam nova tentativa; duas chamadas concorrentes produzem uma única negociação/túnel. |
| PTCP codec | Vetores sintéticos independentes por versão: cabeçalho/corpo, big-endian declarado, `sent`/`recv` somente do corpo e total anterior em B, SYNC/vazio/comandos excepcionais, bytes extras em SYNC e heartbeat, BIND com ou sem campo extra conforme o perfil, comprimento/preenchimento/número mágico/tipo inválidos, truncamento e limites; comportamento divergente entre analisador permissivo e emissor canônico. |
| Contadores e confiabilidade | Virada de PID/janela de deduplicação; LMID fora de ordem; virada de `sent`/`recv`; payload nos limites de MTU do perfil; perda/duplicata/reordenação; ausência de índices de fragmento; prova de que o fluxo não finge confiabilidade quando há lacuna. |
| Realms | BIND/CONN/DISC; payload antes de CONN não é enviado; CONN duplicado; DISC remoto/local; realm desconhecido/colisão; limite de realms; contrapressão; fechamento unilateral; novas tentativas com política de realm novo/reutilizado explicitamente testada. |
| Monitoramento de atividade e tempo | Timeout em cada estágio e prazo limite global; heartbeat de entrada sem saída e estagnação da saída com entrada ativa; cancelamento em cada espera assíncrona; pacote tardio de geração antiga; retirada sem túnel concorrente; nenhum loop infinito. |
| RTSP/HTTP sobre fluxo falso | RTP intercalado atravessando fronteiras de payload; DESCRIBE/SETUP/PLAY; desafio `stale` versus senha errada; somente transporte TCP; Host, URI de Digest, redirecionamento, cookie e SNI preservados; o uso simultâneo de HTTP+RTSP permanece `Unsupported` até perfil validado. |
| Segurança | Registros de logs e erros sem `{SN}`, senha, salt, token, nonce, `{sign}`, Authorization ou URL com credencial; transporte externo bloqueado; dados de teste e RNG determinísticos contêm somente valores sintéticos. |
| Ponta a ponta futura | Nuvem falsa → realm → `dahua-sim` independente → RTSP/HTTP; fluxo principal/secundário e áudio; gravações continuam `Unsupported` até implementação e testes próprios. |

Testes de rede falsa provam consistência interna e segurança das transições; **não** provam interoperabilidade, NAT/CGNAT, firmware, relay, criptografia ponta a ponta ou suporte a gravações. **[I]**

## 8. O que pode e o que não pode ser implementado agora

### Possível sem identidades de aplicativo, usando entradas sintéticas/injetáveis

- Perfis versionados, seleção explícita de rota, máquinas de estados comum/direto/relay/realm/serviço e single-flight. **[I]**
- Analisadores DH-HTTP/XML/JSON e codecs PTCP de rascunho com vetores totalmente sintéticos, mantendo variantes concorrentes separadas. **[I]**
- `RequestSigner`, `InfoDecoder`, `ChannelAuthenticator`, relógio, RNG, datagramas e conectores de fluxo como traits; implementações falsas apenas em testes. **[I]**
- Erros tipados, prazos limite, proibição de fallback, redação de logs, contrapressão, monitoramento de atividade e telemetria de acesso direto/relay. **[I]**
- Túnel genérico de bytes e, após refatoração futura, HTTP/RTSP do `nvr-dahua` sobre fluxo injetado com credenciais sintéticas do dispositivo. **[I]**
- Rede falsa independente com perda, duplicata, reordenação, atraso, corte, estado offline, dispositivo ocupado e falha de autenticação. **[I]**

### Fora do escopo sem credenciais de aplicativo ou especificação oficial

- Assinatura WSSE/DH-HTTP real com identidade de aplicativo; decifragem real de `info` com material criptográfico fixo e compartilhado; derivação/assinatura exata do canal em firmware atual. Serial e usuário/senha do dispositivo, isoladamente, não suprem esses materiais. **[R][C][I]**
- Handshake PTCP direto interoperável enquanto `{sign}` e `0x17`–`0x1b` tiverem semântica conflitante; relay de mídia completo enquanto não houver especificação suficiente de SYNC/ACK, ordem e retransmissão. **[C][I]**
- Fluxos atuais de conta/token DMSS/DoLynk, conta Intelbras/Guardian ou Mibo, seleção de região e código QR proprietário; não presumir que sejam o mesmo Easy4IP comunitário. **[O][I]**
- Matriz de modelos/firmware, IPv6/NAT simétrico/CGNAT, múltiplos realms e portas HTTP+RTSP simultâneas, confiabilidade de mídia e alegação de E2EE. **[C][I]**
- API de Cloud Recording/gravações em nuvem e reprodução/download por PTCP sem documentação e validação próprias; um realm RTSP não implementa `Recordings`. **[O][I]**

**Alternativa oficial, separada:** a página atual de DoLynk Developer anuncia APIs/SDKs, transmissão ao vivo e reprodução. Ela descreve conta de desenvolvedor, autenticação da empresa para desbloquear capacidades completas/produção e chaves de API/tokens. Isso pode fundamentar um adaptador oficial futuro depois de revisar documentação, escopos e termos; **não prova exposição de Easy4IP/PTCP nem autoriza reutilizar identidade do DMSS**. **[O][I]**

## 9. Sequência recomendada e critérios de saída

1. **Agora:** somente arquitetura, traits e implementações falsas; nenhum perfil real habilitado e nenhuma alteração de protocolo nesta tarefa.
2. **Próximo incremento:** erros/timeouts/redação de logs e máquinas de estados contra rede falsa independente; codec apenas com vetores sintéticos versionados.
3. **Integração local:** conectores genéricos em `nvr-dahua`, adaptador em `driver-dahua` atrás de opção desligada e capacidades `None`/`Unsupported`; atualizar documentação somente quando uma capacidade real existir.
4. **Desbloqueio externo:** especificação oficial ou materiais/credenciais legalmente fornecidos, revisão de licença/proveniência/termos e resolução das divergências PTCP/relay. DoLynk oficial é caminho separado, não atalho para copiar Easy4IP.
5. **Validação remota posterior, fora deste trabalho:** somente com autorização escrita do proprietário, registro de modelo, firmware, região e APK, usuário de menor privilégio, uma sessão somente leitura, sem enumeração e parada imediata diante de rejeição de autenticação ou dispositivo ocupado. Teste bem-sucedido valida apenas aquele perfil; não generaliza suporte.

## Fontes

### Comunitárias, fixadas por commit

- **B:** [commit](https://github.com/blackjid/dahua-p2p/commit/345f724f2b95f549f4725195c7d516e7b508c6aa), [README](https://github.com/blackjid/dahua-p2p/blob/345f724f2b95f549f4725195c7d516e7b508c6aa/README.md), [handshake](https://github.com/blackjid/dahua-p2p/blob/345f724f2b95f549f4725195c7d516e7b508c6aa/dh/handshake.go), [DH protocol](https://github.com/blackjid/dahua-p2p/blob/345f724f2b95f549f4725195c7d516e7b508c6aa/dh/protocol.go), [PTCP types](https://github.com/blackjid/dahua-p2p/blob/345f724f2b95f549f4725195c7d516e7b508c6aa/ptcp/types.go), [PTCP session](https://github.com/blackjid/dahua-p2p/blob/345f724f2b95f549f4725195c7d516e7b508c6aa/ptcp/session.go), [tunnel](https://github.com/blackjid/dahua-p2p/blob/345f724f2b95f549f4725195c7d516e7b508c6aa/tunnel/tunnel.go) e [LICENSE](https://github.com/blackjid/dahua-p2p/blob/345f724f2b95f549f4725195c7d516e7b508c6aa/LICENSE).
- **D:** [commit](https://github.com/khoanguyen-3fc/dh-p2p/commit/9158ed08b74cdd153ae5dfe40bf13b247b573ffc), [README](https://github.com/khoanguyen-3fc/dh-p2p/blob/9158ed08b74cdd153ae5dfe40bf13b247b573ffc/README.md), [`src/dh.rs`](https://github.com/khoanguyen-3fc/dh-p2p/blob/9158ed08b74cdd153ae5dfe40bf13b247b573ffc/src/dh.rs), [`src/ptcp.rs`](https://github.com/khoanguyen-3fc/dh-p2p/blob/9158ed08b74cdd153ae5dfe40bf13b247b573ffc/src/ptcp.rs), [`src/main.rs`](https://github.com/khoanguyen-3fc/dh-p2p/blob/9158ed08b74cdd153ae5dfe40bf13b247b573ffc/src/main.rs), [`src/process.rs`](https://github.com/khoanguyen-3fc/dh-p2p/blob/9158ed08b74cdd153ae5dfe40bf13b247b573ffc/src/process.rs), [`main.py`](https://github.com/khoanguyen-3fc/dh-p2p/blob/9158ed08b74cdd153ae5dfe40bf13b247b573ffc/main.py) e [LICENSE](https://github.com/khoanguyen-3fc/dh-p2p/blob/9158ed08b74cdd153ae5dfe40bf13b247b573ffc/LICENSE).
- Divergência adicional já registrada em [notas cloud/serial](cloud-serial.md), incluindo a análise de baixa confiança de `dh-fwd`; nenhum código ou segredo desses projetos foi incorporado.

### Oficiais e locais

- [Dahua Introduces Easy4ip Cloud APP (2016)](https://www.dahuatech.com/about-dahua/news-events/news/product-launches/dahua-introduces-easy4ip-cloud-app): produto/P2P/conta na nuvem, sem protocolo de comunicação.
- [DoLynk Developer](https://www.dahuatech.com/global/products/software/dolynk-cloud/doylnk-product/eco): APIs/SDKs, registro, autenticação da empresa para capacidades completas/produção e chaves de API; escopo Easy4IP não comprovado.
- [Guardian/iSIC FAQ](https://guardian.intelbras.com/faq/faq-isic.html): conexão direta preferida, relay indireto temporário e bloqueio após tentativas de senha.
- [Dahua Terms of Use](https://www.dahuatech.com/global/page/terms-of-use): confidencialidade de credenciais e proibição de acesso não autorizado.
- [Notas Dahua/Intelbras do projeto](../../docs/protocols/dahua-intelbras.md): regra local de não tentar outro transporte depois de rejeição de autenticação.

---

**Resultado desta tarefa:** somente estas notas foram criadas por este trabalho. Nenhum código de protocolo, crate, dado de teste real ou credencial foi adicionado, e nenhum endpoint operacional foi contatado. Nenhum outro arquivo foi modificado por este trabalho.
