# Guardian 2.30.0 — Intelbras Cloud por serial: análise estática direcionada

**Data:** 2026-12-19  
**Escopo:** somente análise estática do APK base, do split `arm64-v8a`, dos DEX/smali, dos recursos e das bibliotecas nativas locais. Nenhum app foi executado; nenhum dispositivo, conta ou endpoint derivado foi contatado; nenhum serial real foi enumerado; nenhuma credencial embutida foi reutilizada.  
**Entregável:** arquitetura de alto nível, nomes de classes/métodos estritamente necessários e limites para uma reimplementação limpa experimental. Não há código proprietário, chaves, tokens, senhas, identidades WSSE, segredos ou seriais reproduzidos neste documento.

## 1. Artefatos e método

| Artefato | Identificação | SHA-256 |
|---|---|---|
| APK base | `br.com.intelbras.guardian.apk`, versão `2.30.0`, versionCode `2026112414` | `13b0fefdf436ee15cae933cfdba3dad5b2c62e3ddfbd8c9ae0a4bad0950840f1` |
| Split nativo | `config.arm64_v8a.apk` | `4c76934fe4d7901dea30d899a3ac0355147b419039169a335fac3c5f332bf2d1` |
| `libt2u.so` | AArch64, sem símbolos de debug | `ae0f3925ecb07609d325143712424db4b7b6c2ea91aa1af421e3121f31c3c076` |
| `libnetsdk.so` | AArch64, sem símbolos de debug | `b3488930fedb95e6153486777bdf92400dc387fedf23463c203b74e0f8f3bee4` |

Foram usados Jadx 1.5.1, Apktool 3.0.3, `strings`, `file` e `readelf`. Saídas temporárias ficaram em `/tmp/opencode/guardian-protocol/`. A inspeção seguiu chamadas entre classes, e não apenas a presença de strings. Quando o decompilador automático distorce o fluxo de controle, o smali foi usado para conferir o ramo efetivo.

**Legenda:** **[F]** fato diretamente observável no artefato; **[I]** inferência racional a partir desses fatos; **[?]** ponto não determinado pela análise estática.

## 2. Resposta executiva

### 2.1 Qual pilha parece ser usada no NVD Intelbras Cloud?

**[I — alta confiança, com escopo explícito]** Para um NVD cadastrado no fluxo comum **Intelbras Cloud com DoLynk desabilitado**, o Guardian 2.30.0 usa:

1. **VVEye/T2U**, em `libt2u.so`, para inicializar o resolvedor, localizar o serial e estabelecer um túnel direto ou relay;
2. uma **porta TCP local em `127.0.0.1`**, retornada por `T2u.AddPortV3`, como extremidade local do túnel;
3. **Dahua NetSDK** sobre essa porta local, com `EM_LOGIN_SPEC_CAP_P2P` (`19`), usuário e senha do gravador;
4. **NetSDK + PlaySDK** para vídeo ao vivo, consulta de gravações e reprodução do conteúdo do NVR.

Em forma compacta:

```text
serial + porta TCP do NVR + usuário/senha do NVR
                  │
                  ▼
       NetSDKVideoDevice / máquina de conexão
                  │ ConnectionMethod.P2P
                  ▼
       VVEye/T2U: resolvedor + AddPortV3(serial)
                  │ rota direta ou relay decidida na biblioteca nativa
                  ▼
       túnel TCP local 127.0.0.1:<porta local>
                  │ destino remoto: porta de serviço do NVR (padrão 37777)
                  ▼
       NetSDK LoginWithHighLevelSecurity, capacidade P2P=19
                  │ fallback LoginEx previsto em certos perfis/erros
                  ▼
       ├─ RealPlayEx + callbacks NetSDK + PlaySDK       (vídeo ao vivo)
       └─ QueryRecordFile/QueryRecordTime
          + PlayBackByTimeEx + PlaySDK                  (reprodução do NVR)
```

**[F]** Esse fluxograma não foi deduzido apenas de nomes de bibliotecas isoladas: há uma cadeia de chamadas entre seleção do dispositivo, abertura do túnel, login NetSDK e mídia.

**[?]** A análise estática não prova qual perfil o servidor atribuirá a cada modelo/firmware/região/conta. Se `isDoLynkEnabled` for true, o app instancia outra implementação. Portanto, a conclusão acima vale para o caminho Intelbras Cloud comum, não para todos os possíveis cadastros de NVD.

### 2.2 Easy4IP/PTCP e Mibo estão descartados?

**Para o caminho acima, sim como atribuição principal; para o APK inteiro, não.**

- **[F]** Easy4IP, OpenSDK, DoLynk e uma pilha nativa PTCP estão presentes no APK.
- **[F]** DoLynk possui perfil próprio, selecionado por `Connections.isDoLynkEnabled`, com `DoLynkVideoDevice`, `AddDoLynkDevicesActivity` e `DoLynkPlaybackActivity`. A classe base `v5.a` desse perfil configura OpenSDK/Easy4IP e carrega `Business`, `RtspStream`, `DHHTTPStream`, `HlsStream` e `OpenSDK`.
- **[F]** As classes do caminho Intelbras Cloud/NetSDK não chamam OpenSDK; a chamada de túnel é `com.vveye.T2u`, não `OpenSDK_LoginManager`/`LoginManager`.
- **[F]** `libt2u.so` não contém os indicadores textuais `PTCP`, `Easy4IP`, `DoLynk`, `TUTK`, `Kalay` ou `Mibo` nas buscas realizadas. Os símbolos PTCP inequívocos (`Dahua::Tou::CPtcp*`, `Src/PTCP/*`) concentram-se em `libLoginComponent.so`, não em `libt2u.so`; o ELF de `libLoginComponent.so` declara dependência de `libOpenSDK.so`.
- **[F]** Easy4IP não é apenas uma string residual: `GetStreamUrlTask` e `RunnableRest` possuem `getEasy4ipP2PPlayAddress`/`getEasy4ipP2pPlayAddress`, que chamam `LoginManager.getP2PPort`. Isso comprova um caminho codificado, não seu uso em todo NVR ou sessão.
- **[F]** DoLynk tem `CategoryCode.NVR`, `DeviceDoLynkApi.deviceId/playInfo`, `GettingAppAccessTokenResponseData` e chamadas `RealTimeParams`/`PlaybackParams` para `OpenSDK_PlayWindow`. **[I]** A associação serial → `deviceId`/`playInfo` é forte, mas não foi totalmente recuperada e não é tratada como fato.
- **[I]** Portanto, reutilizar o resolvedor, as contas, os tokens ou o transporte PTCP de Mibo/Easy4IP nesse caminho do Guardian seria uma hipótese sem suporte e arquiteturalmente errada.
- **[?]** Isso não prova que Easy4IP/PTCP nunca seja usado por outro perfil, por outra versão ou dentro de alguma função nativa não exercitada. Easy4IP e DoLynk podem compartilhar partes do LCOpenSDK, mas têm fluxos de catálogo/autenticação distintos. Também não há prova de equivalência ou incompatibilidade formal entre Mibo, DoLynk e Intelbras Cloud.

**Ressalva importante:** **[F]** `libnetsdk.so` contém as strings `easy4ip`, `Easy4ip` e `T2UServer`, além de classes genéricas `TPTCPClient`. Isso impede afirmar que a biblioteca NetSDK inteira “não contém Easy4IP”. **[I]** `TPTCPClient` isoladamente não deve ser tratado como evidência da pilha PTCP de Easy4IP, e essas strings não alteram a cadeia efetiva observada: o app primeiro abre T2U e depois faz login NetSDK em loopback. A pilha PTCP completa encontrada em `libLoginComponent.so` é evidência muito mais específica.

## 3. Seleção de perfil: por que Intelbras Cloud e DoLynk não são sinônimos

**[F]** O modelo `VideoDeviceModel` possui flags independentes:

- `Connections.isCloudEnabled`;
- `Connections.isDoLynkEnabled`;
- `Connections.isIpEnabled`;
- `Connections.isDdnsEnabled`.

**[F]** `VideoDeviceModel.L()` devolve `isDoLynkEnabled`. Na criação do dispositivo, `hf.c` escolhe:

- `y5.k`, cuja implementação é identificada como `DoLynkVideoDevice`, quando `L()` é true;
- `b6.k0`, identificada como `NetSDKVideoDevice`, quando `L()` é false.

**[F]** Dentro de `NetSDKVideoDevice`, o método `a6.c.j()` adiciona `ConnectionMethod.P2P` somente quando `isCloudEnabled` é true e o serial passa nas validações locais. A ordem do `LinkedHashSet` é IP, DDNS e depois P2P, coerente com a ordem IP → DDNS → Intelbras Cloud documentada nas notas anteriores.

**[F]** O formulário e o modelo usam **37777** como porta de serviço TCP padrão. O recurso `tcp_port_helper` diz exatamente que essa é a porta TCP do dispositivo. Essa porta é o destino remoto dentro do túnel; não é a porta do resolvedor nem a porta local aberta no celular.

**[I]** A seleção é primariamente por **perfil/flag**, não pelo prefixo do serial ou pelo nome comercial “NVD”. Um cliente limpo não deve escolher Easy4IP, DoLynk ou T2U apenas pela marca Intelbras/Dahua/Mibo.

## 4. Fluxo reconstruído e evidências por camada

### 4.1 Inicialização do resolvedor

**[F]** `GuardianApplication.onCreate()` chama:

- `com.vveye.T2u.Init(...)`;
- depois `T2u.Status()`.

**[F]** Os argumentos incluem o host inicial **`intelbrasp2p.com.br`**, a porta **1250** e um terceiro valor sensível embutido. O valor sensível foi deliberadamente omitido. Símbolos nativos como `vv_nat_set_server` e `vv_nat_set_server_key` corroboram as funções de servidor e chave.

**[F]** `libt2u.so` contém implementação de consulta de lista de servidores, DNS IPv4/IPv6, seleção por atraso, NAT, heartbeat, conexão direta e relay. Exemplos de símbolos: `vv_nat_get_server`, `vv_nat_connect*`, `vv_nat_p2p_login`, `vdt_*` e funções de socket UDP.

**[I]** A sinalização inicial provavelmente usa UDP, pelos sockets e logs nativos, mas a chamada Java por si só não prova o transporte de cada mensagem. A porta 1250 é o **resolvedor inicial configurado**, não uma garantia de que todos os servidores subsequentemente listados usarão o mesmo host/porta.

**[?]** Formato dos pacotes, autenticação, derivação de chaves, criptografia e política atual de lista de servidores não foram reconstruídos.

### 4.2 Resolução do serial e abertura do túnel

**[F]** Na máquina `a6.c`, os métodos `b()`/`f()` chamam `d(id, servicePort, serial)` quando o método escolhido é P2P. Isso encadeia para `br.com.intelbras.guardianrefactor.devices.dahuaNetSDK.connection.p2p.c.a()` e sua classe auxiliar `a`.

**[F]** A classe auxiliar chama `T2u.AddPortV3(...)` com:

1. o serial do dispositivo;
2. um segundo valor sensível embutido, omitido neste relatório;
3. `127.0.0.1`;
4. a porta de serviço remota configurada;
5. zero no último argumento.

**[F]** O retorno positivo é tratado como identificador/porta local. O app consulta `T2u.PortStatus(...)`; em falha, chama `T2u.DelPort(...)` e produz um `P2PError`. O smali confirma que, no ramo de sucesso, o identificador é preservado — uma interpretação literal do Java automático poderia induzir ao erro contrário.

**[F]** Depois, `a6.c` usa `127.0.0.1` e essa porta local no login NetSDK. Assim, a arquitetura é de **túnel local**, e não de conexão direta do NetSDK ao host público do NVR.

**[F]** As únicas referências a `T2u` encontradas no smali do app são `Init`, `Status`, `Query`, `AddPortV3`, `PortStatus`, `PortStatusEx` e `DelPort`. O caminho usa a variante TCP `AddPortV3`; não chama `AddUdpPortV3`.

**[I]** O último argumento zero parece solicitar alocação automática de porta local, mas sua semântica exata só poderia ser confirmada na implementação nativa ou na documentação. O essencial é que o valor retornado é subsequentemente usado como porta TCP local.

### 4.3 Login no dispositivo: NetSDK, não login Easy4IP

**[F]** `a6.c` chama `INetSDK.LoginWithHighLevelSecurity(...)` com:

- host `127.0.0.1` no caso P2P;
- porta local retornada pelo T2U;
- `emSpecCap = 0x13` (`19`) no caso P2P;
- `emSpecCap = 0x14` (`20`) nos acessos IP/DDNS;
- usuário e senha provenientes do modelo do dispositivo.

**[F]** `EM_LOGIN_SPAC_CAP_TYPE` associa `0x13` a `EM_LOGIN_SPEC_CAP_P2P` e `0x14` a `EM_LOGIN_SPEC_CAP_MOBILE`.

**[F]** Também existe `INetSDK.LoginEx(...)`: ele é usado no modo de compatibilidade e como fallback em condições previstas pela máquina de conexão. Depois do login, o app consulta versão/modelo/serial e dados do dispositivo com o identificador NetSDK.

**[I]** A porta remota padrão 37777 e as APIs NetSDK indicam o protocolo privado Dahua/Intelbras-1 dentro do túnel. Não há base para trocar essa etapa por PTCP, HTTP Digest ou RTSP sem validação específica.

### 4.4 Conta Intelbras e tokens: fronteira separada

**[F]** O app possui APIs HTTP distintas:

- `api.conta.intelbras.com/auth/`, com interface `of.a` e operação de refresh `token`;
- `api-guardian.intelbras.com.br:8443/`, com `of.e`, incluindo `api/v2/auth/mobile/login/`, sincronização de dispositivos, grupos, compartilhamentos e capacidades;
- interceptor `mf.b` que acrescenta `Authorization` a partir de `hf.l1.d()`;
- API DoLynk separada, com headers como `AppAccessToken`, `AccessKey`, `Timestamp`, `Nonce` e `Sign`.

**[F]** Nenhum desses tokens aparece como argumento de `T2u.Init`, `T2u.AddPortV3` ou dos logins NetSDK no caminho analisado. As chamadas do túnel recebem serial, valores embutidos e porta; o login NetSDK recebe as credenciais do NVR.

**[I]** O transporte Intelbras Cloud observado não depende de um token de acesso da Conta Intelbras nas chamadas examinadas. Isso **não** prova que o app permite usar a interface sem conta, nem que conta/token sejam desnecessários para sincronização, compartilhamento, Gravação em Nuvem ou DoLynk.

**[?]** O ciclo de vida dos tokens da conta, a autorização de integração inicial e eventual exigência do servidor por perfil/região continuam abertos.

### 4.5 Direta/P2P versus indireto/relay

**[F]** `T2u.PortStatusEx(...)` preenche um buffer interpretado como `P2pBufferModel`, com campos:

- `ip`;
- `port`;
- `proxy`;
- `remoteNatType`;
- `localNatType`.

**[F]** O formato nativo correspondente é visível em `libt2u.so.strings`. O método `NetSDKVideoDevice.f0()` retorna true quando `proxy > 0`; a UI usa esse resultado para acionar o tratamento/temporizador de relay. `NetSDKVideoDevice.R0()` usa `T2u.Query(serial)` para estado online.

**[F]** A biblioteca nativa contém tentativas de TCP direto, endereços LAN/Internet/IPv6, registro e envio via relay IPv4/IPv6, detecção de NAT e seleção de servidor. Os recursos do app têm os rótulos `Direta [P2P]` e `Indireta [Relay]`.

**[I]** `proxy > 0` é o indicador usado pelo app para tratar a conexão como relay. A escolha efetiva entre direto e relay ocorre dentro de `libt2u.so`, não em uma máquina de estados Java completamente visível.

**[?]** Não foram determinados a prioridade exata, os temporizadores, o comportamento sob CGNAT/NAT simétrico, os limites de relay, a concorrência por serial e se cada modo criptografa sinalização/mídia de que forma. As constantes `P2P_LINK_LOCAL/THROUGH/UDPRELAY/TCPRELAY` encontradas em `OpenSDK_Define` pertencem ao OpenSDK e não devem ser atribuídas automaticamente ao T2U.

### 4.6 Vídeo ao vivo e reprodução do NVR

**[F]** No caminho `NetSDKDevice`/`NetSDKVideoDevice`:

- vídeo ao vivo: `INetSDK.RealPlayEx`, `SetRealDataCallBackEx`, `IPlaySDK.PLAYOpenStream`, `PLAYPlay` e callbacks de dados/decodificação;
- busca: `INetSDK.QueryRecordFile` e `QueryRecordTime`;
- reprodução: `INetSDK.PlayBackByTimeEx`, seguida de PlaySDK;
- controle: `FastPlayBack`, `SlowPlayBack`, `PLAYGetPlayedTimeEx`;
- encerramento: `StopRealPlayEx`, `StopPlayBack`, `INetSDK.Logout` e `T2u.DelPort`.

**[F]** O app também consulta informações de hora do dispositivo. Isso é relevante para alinhar busca e timestamps, mas não revela sozinho fuso histórico/DST ou a semântica de todos os frames.

**[I]** Vídeo ao vivo e reprodução comum reutilizam a mesma sessão NetSDK estabelecida sobre o túnel T2U. Não há chamada OpenSDK `PaaSStreamUrlReal`, `PaaSStreamUrlTimePlayback` ou `PaaSStreamUrlFilePlayback` nesse caminho.

**[?]** O formato binário do login, a manutenção de sessão, as estruturas `NET_TIME`/`NET_RECORDFILE_INFO`, os frames de mídia, a criptografia opcional e os timestamps absolutos não foram reconstruídos. Declarações `DownloadBy...` existentes em `INetSDK` não provam, por si só, um fluxo de download completo no app; ele não foi reconstruído aqui.

### 4.7 Dependências ELF e fronteiras entre as pilhas

**[F]** As dependências ELF confirmam ecossistemas distintos:

- `libjninetsdk.so` declara `NEEDED` para `libnetsdk.so` e `libconfigsdk.so`; a ponte JNI exporta funções `CLIENT_*` de login e mídia. `IPlaySDK.<clinit>` carrega `jniplay` e `play`, e `libjniplay.so` declara `NEEDED` para `libplay.so`.
- `libOpenSDK.so` declara `NEEDED` para `libNetConfig.so` e `libNetManager.so`; `libBusiness.so` depende de `libOpenSDK.so` e `libLoginComponent.so`; `libLoginComponent.so` depende de `libOpenSDK.so`. As bibliotecas `libDHHTTPStream.so`, `libRtspStream.so` e `libHlsStream.so` também declaram dependência de `libOpenSDK.so`.

**[I]** Isso coloca NetSDK/PlaySDK e LCOpenSDK/PTCP em cadeias nativas diferentes da biblioteca T2U. Easy4IP e DoLynk podem compartilhar o segundo ecossistema sem compartilhar o primeiro.

**[F]** `libplay.so` contém funções de decodificação, renderização e gravação local. **[I]** Essa camada não é responsável pela resolução cloud, login P2P ou seleção de relay; sua presença não deve ser usada para atribuir reprodução a Easy4IP ou DoLynk.

**[F]** Também existem APIs de resolução legadas `GetDVRIPByResolveSvr` em `libnetsdk.so`/`libNetManager.so` e mecanismos LCOpenSDK como `DnsResolve`, `getP2pServerTypeBySn`, `configureP2PServers` e `decryptP2PServiceInfo`. **[?]** Uma chamada direta a esses resolvedores no caminho Intelbras comum não foi comprovada; eles não devem ser misturados com o `T2u.Init` identificado acima. Da mesma forma, a presença de `libCommonSDK.so` não comprova seu uso na reprodução principal.

## 5. Comparação: Guardian/Intelbras Cloud × Easy4IP × DoLynk × Mibo

| Camada | Intelbras Cloud comum no Guardian | Easy4IP/LCOpenSDK genérico | DoLynk no Guardian | Mibo Smart |
|---|---|---|---|---|
| Seletor estático | `isCloudEnabled` → P2P dentro de `NetSDKVideoDevice` | `v5.a.<clinit>` configura OpenSDK/Easy4IP; uso por sessão não determinado | `isDoLynkEnabled` → `DoLynkVideoDevice` | Base Easy4IP documentada em `mibo.md`, sem equivalência com o seletor Guardian |
| Resolvedor | `T2u.Init`, host inicial Intelbras na porta 1250; lista dinâmica nativa | `openapi.easy4ip.com:443`, `GetServerConfig` e `LoginManager` | `open-api-fk.dolynkcloud.com`, `DeviceDoLynkApi.deviceId/playInfo` | Indicadores Easy4IP/P2P/ICE no APK Mibo; não transferir hosts/contas |
| Túnel | `T2u.AddPortV3` → TCP loopback; `proxy`/NAT | `getP2PPort`/`getEasy4ipP2PPlayAddress`, `P2PLinkType` e PTCP nativo | LCOpenSDK com `deviceId`/`playInfo`; P2P e MTS são modos distintos | P2P/ICE/relay genérico; implementações comunitárias não provam NVD |
| Login no aparelho | NetSDK `LoginWithHighLevelSecurity`, capacidade P2P; usuário/senha do NVR | `LoginManager.getNetSDKHandler` e APIs OpenSDK | `GettingAppAccessTokenResponseData.appAccessToken/validitySeconds` e APIs DoLynk | Conta Mibo/chave de acesso são fronteiras próprias |
| Vídeo ao vivo/reprodução | NetSDK + PlaySDK | OpenSDK/player e rotas `PaaSStreamUrl*` | `DoLynkRecordingsBodyRequest`/`DoLynkRecording` + `PlaybackParams` em `OpenSDK_PlayWindow` | Recursos genéricos não estabelecem suporte a NVD/reprodução |
| Conta/token | API Conta/Guardian separada; nenhum token nas chamadas T2U/NetSDK | Configuração Easy4IP própria, com valores sensíveis omitidos | Token DoLynk e assinatura de requisições próprios | Conta e tokens Mibo não devem ser reutilizados |

**[F]** Easy4IP e DoLynk compartilham partes do LCOpenSDK nativo, mas possuem hosts, modelos e tokens distintos. **[I]** Isso os torna relacionados, não sinônimos; a associação serial → `deviceId`/`playInfo` no DoLynk permanece inferência. A semelhança de componentes Dahua não justifica tratar Intelbras Cloud, Easy4IP, DoLynk e Mibo como o mesmo protocolo, conta ou serviço.

## 6. O que é fato estático, inferência e desconhecido

### 6.1 Fatos estáticos **[F]**

1. Existe seleção explícita entre `NetSDKVideoDevice` e `DoLynkVideoDevice` por `isDoLynkEnabled`.
2. No caminho NetSDK, `isCloudEnabled` adiciona `ConnectionMethod.P2P`.
3. O serial e a porta de serviço alimentam `T2u.AddPortV3`; o resultado é uma porta local em `127.0.0.1`.
4. O resolvedor inicial configurado é `intelbrasp2p.com.br:1250`; existe material sensível embutido, não reproduzido aqui.
5. O login seguinte é NetSDK com `EM_LOGIN_SPEC_CAP_P2P=19` e credenciais do dispositivo; IP/DDNS usa a capacidade de dispositivo móvel `20`.
6. A porta de serviço padrão é 37777.
7. Vídeo ao vivo e reprodução comum usam `RealPlayEx`, `QueryRecordFile`, `QueryRecordTime` e `PlayBackByTimeEx` com PlaySDK.
8. O estado T2U expõe `proxy` e tipos NAT; `proxy > 0` aciona o tratamento de relay no app.
9. Easy4IP/OpenSDK/DoLynk e símbolos PTCP existem fora do caminho T2U comum; Easy4IP e DoLynk compartilham LCOpenSDK, mas têm fluxos de catálogo/autenticação distintos.
10. Existem APIs e tokens de Conta Intelbras/Guardian e DoLynk, separados das chamadas T2U/NetSDK examinadas.
11. As dependências ELF confirmam cadeias NetSDK/PlaySDK e LCOpenSDK distintas; PlaySDK decodifica/renderiza mídia e não resolve cloud ou relay.
12. Easy4IP possui configuração e chamadas `getEasy4ipP2PPlayAddress` → `LoginManager.getP2PPort`, portanto não é apenas uma string residual.
13. DoLynk contém `CategoryCode.NVR`, `deviceId`/`playInfo`, token próprio e chamadas `RealTimeParams`/`PlaybackParams` para `OpenSDK_PlayWindow`.

### 6.2 Inferências **[I]**

1. **Alta confiança:** o caminho NVD Intelbras Cloud comum é T2U/VVEye + túnel loopback + NetSDK/PlaySDK, não Easy4IP/PTCP.
2. **Alta confiança:** a mídia nesse caminho usa o protocolo privado NetSDK dentro do túnel; CGI/RTSP não deve ser presumido.
3. **Média/alta:** a sinalização T2U usa UDP e seleção nativa de rota direta/relay; os detalhes de cada pacote não foram lidos.
4. **Média:** a Conta Intelbras não é necessária para o transporte nas chamadas observadas, embora possa ser exigida pela UI ou por outros serviços.
5. **Alta:** uma implementação Mibo/Easy4IP não deve ser presumida compatível com uma reimplementação limpa do Guardian.

### 6.3 Não determinado **[?]**

- mensagens, enquadramento, criptografia e derivação de chaves T2U/VVEye;
- identidade legítima de cliente e ciclo de vida das credenciais do resolvedor/canal;
- desafio/resposta e manutenção de sessão do login NetSDK de alto nível;
- formato de mídia NetSDK e timestamps absolutos de reprodução;
- lista atual de resolvedores, elegibilidade de seriais e perfil enviado pelo servidor;
- compatibilidade por NVD/iNVD, firmware, região e conta;
- limites de relay, sessões/realms e multiplexação;
- segurança ponta a ponta e visibilidade do relay;
- mapeamento completo serial → `deviceId`/`playInfo` no DoLynk e critério de seleção entre Easy4IP e DoLynk quando compartilham LCOpenSDK;
- uso efetivo dos resolvedores legados `GetDVRIPByResolveSvr` e de `libCommonSDK.so` no caminho principal;
- comportamento efetivo em execução, que não foi testado pelo escopo desta pesquisa.

## 7. Mínimo necessário para uma reimplementação limpa experimental

### 7.1 Separar perfis e interfaces

Criar, somente quando houver autorização para implementar, perfis explícitos como `GuardianIntelbrasT2U`, `Easy4IpOpenSdk`, `DoLynkOpenSdk` e `MiboEasy4Ip`. Easy4IP e DoLynk podem compartilhar interfaces de transporte LCOpenSDK, mas não catálogos, contas ou tokens. Não colocar detalhes do fornecedor em `core`, `media` ou `ui`.

Interfaces mínimas:

- `CloudDirectory`: estado online e resolução do identificador;
- `TunnelFactory`: abertura e fechamento do túnel, expondo a rota `Direct` ou `Relay`;
- `LocalTcpTunnel`: stream local somente em loopback para a porta remota;
- `DeviceSession`: login, manutenção da sessão, logout e erros distintos de canal e de dispositivo;
- `Live` e `Recordings`: operações sobre a sessão, sem presumir HTTP/RTSP.

Entradas mínimas do usuário/proprietário: serial autorizado, modelo/firmware, porta TCP de serviço (padrão 37777), usuário/senha do NVR no vault e perfil/região confirmado. Credenciais de conta, canal P2P, dispositivo e sessão devem permanecer separadas.

### 7.2 Especificação mínima a obter por via lícita

1. **T2U/VVEye:** inicialização do cliente, consulta e lista de resolvedores, registro e consulta do serial, autenticação do canal, negociação direta/relay, heartbeat, reconexão, criptografia e encerramento.
2. **Túnel local:** semântica de `AddPortV3` e da porta retornada, limite de conexões, cancelamento e limpeza em todas as falhas.
3. **NetSDK privado:** login de alto nível e fallback, capacidade P2P, informações do dispositivo e canais, manutenção da sessão, erros, `QueryRecordFile`/`QueryRecordTime`, `RealPlayEx`/`PlayBackByTimeEx`, demultiplexação e timestamps.
4. **Conta/serviços:** somente se o escopo incluir sincronização, compartilhamento ou Cloud Recording; documentar separadamente tokens e escopos. Não presumir que um token OAuth substitui a identidade T2U.
5. **Outros perfis, se forem escopados:** Easy4IP/`getP2PPort`/PTCP e DoLynk/`deviceId`/`playInfo`/token exigem especificações próprias, mesmo quando compartilharem LCOpenSDK. Não reutilizar o mapeamento serial → `deviceId`/`playInfo` como fato antes de comprová-lo.
6. **Via oficial preferencial:** documentação/SDK Intelbras ou Dahua com licença e termos claros. Binários do APK e valores embutidos não são uma especificação aberta nem material reutilizável.

### 7.3 Fatias experimentais defensáveis

1. **Somente simulação, sem rede real:** implementar a máquina de estados e um resolvedor, túnel e NetSDK falsos e independentes, com seriais e chaves sintéticas. Testar estado offline, timeout, autenticação de canal versus autenticação do NVR, perda, reordenação, reconexão limitada e encerramento. Isso prova consistência interna, não interoperabilidade.
2. **Reprodução direta em LAN, projeto separado:** continuar a via documentada CGI + RTSP do Caracal. É útil e não depende de T2U, mas não deve ser apresentada como compatibilidade com o fluxo cloud do Guardian.
3. **Cloud real somente após especificação e autorização:** começar por login e informações do dispositivo em uma única sessão somente leitura; depois vídeo ao vivo; só então `days/find/play`. Relay e download paralelo ficam `Unsupported` até limites e timestamps serem conhecidos.
4. **Concorrência:** o core pode antecipar arquivos e abrir até quatro downloads, além de transmissões ao vivo. Se o túnel T2U/NetSDK não multiplexar sessões comprovadamente, é necessário agendamento e capacidade explícita; caso contrário, não expor reprodução/download cloud.

### 7.4 Correção arquitetural para o Caracal

**[I]** Apontar o cliente HTTP/RTSP atual para `127.0.0.1:<porta T2U>` **não basta**. No caminho observado, essa porta fala NetSDK privado, não necessariamente HTTP CGI ou RTSP. Uma fase cloud do Caracal precisa de um cliente NetSDK próprio ou de um SDK oficial licenciado. Os conectores HTTP/RTSP só poderão ser reutilizados após a separação e validação de outra porta ou de outro serviço compatível.

## 8. Bloqueadores para implementar login real com segurança

1. **Identidade e credenciais legítimas ausentes.** Existem valores embutidos na inicialização do resolvedor e na abertura do canal, mas não podem ser extraídos ou reutilizados. Usuário e senha do NVR, sozinhos, não suprem essa identidade de cliente. É necessário um processo oficial de provisionamento e documentação.
2. **Protocolo T2U não especificado.** Sem enquadramento, autenticação, criptografia, NAT/relay e heartbeat, qualquer cliente real seria adivinhação e poderia causar bloqueios ou acesso indevido.
3. **Protocolo NetSDK incompleto.** As notas atuais do projeto cobrem HTTP/RTSP e RPC2 parcial, não o login de alto nível e a mídia necessários para reproduzir o Guardian.
4. **Perfil dinâmico desconhecido.** `isDoLynkEnabled`, catálogos, região, conta e firmware podem mudar o caminho. A seleção em runtime entre Easy4IP e DoLynk e o mapeamento serial → `deviceId`/`playInfo` também não foram comprovados. Não há como garantir que todo NVD usará o perfil comum apenas pelo APK.
5. **Conta e tokens não generalizáveis.** Conta Intelbras, DoLynk `AppAccessToken` e conta/chave Mibo têm escopos diferentes. Não há evidência para intercambiar esses tokens com T2U.
6. **Segurança não comprovada.** O `network_security_config` permite tráfego sem criptografia na configuração base e restringe domínios específicos; isso não prova proteção do túnel. Não se deve herdar `AcceptAnyCert` de LAN para Internet nem prometer E2EE ou relay opaco.
7. **Reprodução e concorrência não validadas.** Fuso/DST, keyframes, `at`, VFR/B-frames, limites de sessão e leitura antecipada/download paralelo podem impedir reprodução e download corretos mesmo após o login.
8. **Autorização, termos e licenças.** São necessários autorização escrita do proprietário, usuário de menor privilégio, revisão de ToS/engenharia reversa e licenças dos SDKs. O APK não concede esses direitos.
9. **Risco de bloqueio e abuso.** Teste real futuro deve ser único, somente leitura, com tentativas limitadas e parada imediata em 401/403, bloqueio ou disputa de relay. Enumeração de seriais, rajada de logins e contorno de autenticação ficam fora do escopo.

**Conclusão operativa:** neste estado, é seguro projetar interfaces e simuladores e avançar a reprodução direta documentada. **Não é seguro nem tecnicamente fundamentado implementar login Intelbras Cloud real** sem identidade legítima, especificação T2U/NetSDK e validação autorizada do perfil exato de NVD.

## 9. Impacto nas notas anteriores

- `guardian.md` deixava em aberto resolvedor, sequência de autenticação e reprodução. Este relatório resolve parcialmente esses pontos **em nível estático/arquitetural**; não resolve o protocolo de comunicação, a criptografia ou a compatibilidade dinâmica.
- O mapa genérico de `cloud-serial.md` que termina em PTCP descreve referências comunitárias Easy4IP, não deve ser lido como o fluxo comprovado do Guardian. Para o perfil comum Guardian, o mapa correto termina em **T2U → NetSDK privado**.
- A proposta de fase D em `gravacoes-architecture.md` que começa por `Easy4ip/PTCP` deve ser registrada como perfil **Easy4IP/DoLynk/Mibo**, não como implementação padrão de Intelbras Cloud/Guardian. Easy4IP e DoLynk são relacionados, mas não sinônimos. Uma fase Guardian exigiria outro perfil T2U e uma sessão NetSDK; a fase A de reprodução direta CGI/RTSP permanece independente e válida.
- Nenhuma dessas notas foi alterada; este documento é o único arquivo criado no repositório por esta análise.

## 10. Índices de evidência não sensível

Os nomes abaixo permitem auditar a cadeia sem reproduzir código:

- Seleção: `VideoDeviceModel`, `Connections`, `VideoDeviceModel.L()`, `hf.c`, `b6.k0` (`NetSDKVideoDevice`), `y5.k` (`DoLynkVideoDevice`).
- Conexão: `a6.c` métodos `b()`, `f()`, `d()`, `j()`; `ConnectionMethod`; `EM_LOGIN_SPAC_CAP_TYPE`.
- T2U: `GuardianApplication.onCreate()`, `connection.p2p.c`, classe auxiliar `connection.p2p.a`, `P2pBufferModel`, `com.vveye.T2u` e `libt2u.so`.
- NetSDK/mídia: `com.company.NetSDK.INetSDK`, `com.company.PlaySDK.IPlaySDK`, `br.com.intelbras.guardianrefactor.devices.dahuaNetSDK.o` (`NetSDKDevice`) e `b6.k0`.
- Conta: `k6.a`, `of.a`, `of.e`, `of.d`, `mf.b`.
- OpenSDK separado: `v5.a`, `com.open.opensdk.OpenSDK_Define`, `com.open.opensdk.login.Login`, `com.open.common.login.LoginManager`, `libLoginComponent.so`.
- Easy4IP/DoLynk: `CategoryCode`, `DeviceDoLynkApi`, `GettingAppAccessTokenResponseData`, `GetStreamUrlTask`, `RunnableRest`, `b6.m`, `y5.h`, `RealTimeParams`, `PlaybackParams` e `OpenSDK_PlayWindow`.
- Smali temporário principal: `/tmp/opencode/guardian-protocol/apktool-base/smali/a6/c.smali`, `.../connection/p2p/{a,c}.smali`, `.../GuardianApplication.smali`, `.../b6/{k0,v}.smali` e `.../devices/dahuaNetSDK/o.smali`.
- Strings nativas: `/tmp/opencode/guardian-apk/static/arm64__lib__arm64-v8a__libt2u.so.strings`, `...__libnetsdk.so.strings` e `...__libLoginComponent.so.strings`.
- Dependências ELF e chamadas nativas: `/tmp/opencode/guardian-protocol/native/*.dynamic.txt`, `v5a-calls.txt`, `focused-opensdk-calls.txt`, `dex1-enums.txt`, `dex2-enums.txt` e `play-loader-strings.txt`.
