# Intelbras Cloud por serial/QR: situação e limites

**Data da análise:** 2026-12-19  
**Artefato de referência:** Intelbras Guardian 2.30.0 (`br.com.intelbras.guardian`), análise estática do APK base e do split `arm64-v8a`.

## Resumo executivo

O login real pela Intelbras Cloud **não está implementado no Caracal e não é tecnicamente fundamentado com as evidências públicas atuais**.

No fluxo comum de NVD com Intelbras Cloud e DoLynk desabilitado, o Guardian não usa o caminho Easy4IP/PTCP investigado inicialmente. A cadeia observada é:

```text
serial + porta TCP do NVR (padrão 37777) + usuário/senha do NVR
  → VVEye/T2U: resolvedor e túnel direto ou relay
  → porta TCP local em 127.0.0.1
  → NetSDK privado Dahua/Intelbras-1
  → login com EM_LOGIN_SPEC_CAP_P2P = 19
  → NetSDK/PlaySDK para live, busca e reprodução
```

Easy4IP/OpenSDK existe no mesmo APK, mas em um perfil DoLynk separado, selecionado por `isDoLynkEnabled`. Mibo, DoLynk e Guardian não devem compartilhar contas, tokens ou implementações por presunção.

## Evidência e confiança

Legenda: **[F]** fato estático no artefato; **[I]** inferência; **[?]** não determinado.

- **[F]** O modelo do dispositivo possui flags independentes `isCloudEnabled`, `isDoLynkEnabled`, `isIpEnabled` e `isDdnsEnabled`.
- **[F]** O caminho NetSDK adiciona `ConnectionMethod.P2P` quando `isCloudEnabled` está ativo; a ordem documentada é IP → DDNS → Cloud.
- **[F]** `T2u.AddPortV3` recebe serial e porta de serviço remota e retorna uma porta local usada em `127.0.0.1`.
- **[F]** O login seguinte usa `LoginWithHighLevelSecurity`, capacidade P2P `19`; IP/DDNS usa capacidade `20`.
- **[F]** Live e playback usam APIs NetSDK/PlaySDK, incluindo `RealPlayEx`, `QueryRecordFile`, `QueryRecordTime` e `PlayBackByTimeEx`.
- **[F]** `T2u.PortStatusEx` expõe `proxy` e tipos NAT; `proxy > 0` aciona o tratamento de relay na UI.
- **[I — alta confiança, escopo limitado]** Para o fluxo Intelbras Cloud comum, a pilha é T2U/VVEye + NetSDK, não Easy4IP/PTCP.
- **[?]** O servidor pode atribuir outro perfil por modelo, firmware, região ou conta. A análise estática não prova o perfil efetivo em runtime.

## Perfis que precisam permanecer separados

| Perfil | Transporte e login observados | Estado no Caracal |
|---|---|---|
| **Intelbras Cloud comum / Guardian** | T2U/VVEye → túnel TCP local → NetSDK P2P privado | Não implementado; bloqueado por identidade e especificação ausentes |
| **Easy4IP genérico** | OpenSDK/LoginManager, PTCP e `getP2PPort` | Somente pesquisa comunitária; não é o perfil padrão do Guardian |
| **DoLynk** | OpenSDK, `deviceId`/`playInfo`, token e APIs próprias | Não implementado; exige conta, escopos e termos DoLynk |
| **Mibo Smart** | Base Easy4IP e componentes próprios de câmeras/automação | Não comprovada compatibilidade com NVD; não generalizar |

Easy4IP e DoLynk compartilham partes do LCOpenSDK, mas **não são sinônimos**. O mapeamento serial → `deviceId`/`playInfo` e a seleção efetiva em runtime não foram comprovados.

## Por que não implementamos o login real agora

1. **Identidade legítima de cliente ausente.** `T2u.Init` e `T2u.AddPortV3` recebem valores sensíveis embutidos no aplicativo, além do serial. Esses valores não foram extraídos, reproduzidos ou reutilizados. Usuário e senha do NVR não suprem essa identidade.
2. **T2U/VVEye não especificado.** Enquadramento, autenticação, criptografia, lista de resolvedores, NAT/relay, heartbeat e encerramento não foram reconstruídos.
3. **NetSDK privado incompleto.** O Caracal possui HTTP CGI, RTSP e RPC2 parcial, não o login de alto nível, a sessão e a mídia NetSDK exigidos pelo Guardian.
4. **HTTP/RTSP atual não basta.** A porta local do túnel fala o protocolo privado NetSDK; apontá-la para o cliente CGI/RTSP existente não implementa o fluxo do Guardian.
5. **Perfil dinâmico.** Catálogo, região, conta e firmware podem selecionar DoLynk em vez do caminho T2U.
6. **Playback e concorrência.** Fuso/DST, timestamps, VFR/B-frames e limites de sessões/realms continuam sem validação. Replay e download abrem streams concorrentes.
7. **Termos e licenças.** O APK e seus SDKs não concedem reutilização. Engenharia reversa, distribuição e uso do serviço exigem revisão própria; este documento não é parecer jurídico.

## O que é seguro implementar agora

- Interfaces e máquinas de estado com resolvedor, túnel e sessão falsos, usando seriais e chaves sintéticas.
- Erros separados como `UnknownCloudProfile`, `Offline`, `ChannelAuthRequired`, `DeviceAuth` e `DeviceBusy`.
- Testes de timeout, perda, reconexão limitada e encerramento, sem contato com serviços reais.
- Onboarding manual de serial e QR somente em formato confirmado; conteúdo desconhecido retorna `Unsupported`.
- **Gravações LAN pelo caminho documentado** `mediaFileFind.cgi` + RTSP `/cam/playback`, independentemente da cloud.

Não são seguros nem fundamentados neste estado: extrair identidades do APK, reutilizar chaves fixas, enumerar seriais, testar credenciais, contornar autenticação ou apresentar um cliente simulado como compatível com a Intelbras Cloud.

## Condições para retomar o login cloud

- Documentação e termos oficiais Intelbras/Dahua para T2U/VVEye e NetSDK, incluindo identidade legítima de cliente e provisionamento.
- Modelo, firmware, região e perfil efektif do aparelho autorizado.
- Autorização escrita do proprietário, usuário de menor privilégio e teste único somente leitura, com parada imediata em 401/403, bloqueio ou disputa de relay.
- Evidência de concorrência e timestamps antes de expor playback/download cloud.

## Relação com as gravações LAN

A implementação de gravações LAN não depende de T2U, Easy4IP ou Conta Intelbras. Ela usa a API HTTP documentada e o RTSP direto já presentes no driver. Sucesso nesse caminho **não comprova** login cloud, P2P, relay ou compatibilidade com o fluxo NetSDK do Guardian.

## Fontes primárias da análise

- Guardian 2.30.0, APK base SHA-256 `13b0fefdf436ee15cae933cfdba3dad5b2c62e3ddfbd8c9ae0a4bad0950840f1`.
- Split nativo SHA-256 `4c76934fe4d7901dea30d899a3ac0355147b419039169a335fac3c5f332bf2d1`.
- [Manual oficial do Guardian](https://guardian.intelbras.com/manual/guardian/pt-br).
- Notas detalhadas e não sensíveis em `research_notes/Guardian Mibo e gravações/guardian-protocol.md` e `easy4ip-cleanroom.md`.

Nenhum app foi executado e nenhum dispositivo, conta ou endpoint real foi contatado durante esta análise.
