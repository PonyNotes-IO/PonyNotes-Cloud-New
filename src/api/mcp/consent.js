"use strict";
const el = (id) => document.getElementById(id);
const manage = location.pathname.endsWith("/connections");
const oauthRequest = Object.fromEntries(new URLSearchParams(location.search));
let accessToken;
let sms = false;

if (manage) {
  document.title = "管理 WorkBuddy 授权";
  document.querySelector("h1").textContent = "管理 WorkBuddy 授权";
  el("scope").textContent = "撤销后，WorkBuddy 将无法继续访问你的笔记。";
}
el("approve").hidden = el("deny").hidden = manage;
el("revoke").hidden = !manage;
el("switch").onclick = () => {
  sms = !sms;
  el("password-label").hidden = sms;
  el("password").required = !sms;
  el("otp-label").hidden = el("send").hidden = !sms;
  el("otp").required = sms;
  el("switch").textContent = sms ? "使用密码" : "使用短信验证码";
};
function identifier() {
  const value = el("account").value.trim();
  if (value.includes("@")) return {email: value};
  return {phone: /^1\d{10}$/.test(value) ? "+86" + value : value};
}
async function post(url, data, bearer) {
  const headers = {"Content-Type": "application/json"};
  if (bearer) headers.Authorization = "Bearer " + bearer;
  const response = await fetch(url, {method:"POST", headers, body:JSON.stringify(data), credentials:"omit", cache:"no-store"});
  if (!response.ok) throw new Error(String(response.status));
  return response.json();
}
async function action(button, run, failure) {
  button.disabled = true;
  el("status").textContent = "";
  try { await run(); } catch { el("status").textContent = failure; }
  finally { button.disabled = false; }
}
el("send").onclick = () => action(el("send"), async () => {
  const {phone} = identifier();
  if (!phone) { el("status").textContent = "请输入已注册的手机号。"; return; }
  await post("/gotrue/otp", {phone, create_user:false});
  el("status").textContent = "验证码已发送。";
}, "发送失败，请检查手机号，稍后再试。");
el("login").onsubmit = (event) => {
  event.preventDefault();
  action(el("signin"), async () => {
    const id = identifier();
    const result = sms ? await post("/gotrue/verify", {phone:id.phone, token:el("otp").value.trim(), type:"sms"})
      : await post("/gotrue/token?grant_type=password", {...id, password:el("password").value});
    if (!result.access_token || !result.user) throw new Error("login");
    accessToken = result.access_token;
    el("identity").textContent = "当前账号 " + (result.user.email || result.user.phone || el("account").value);
    el("login").reset();
    el("login").hidden = true;
    el("decision").hidden = false;
  }, "登录失败，请检查账号和凭据后重试。");
};
for (const [id, approve] of [["approve", true], ["deny", false]]) {
  el(id).onclick = () => action(el(id), async () => {
    const result = await post("/api/mcp/oauth/consent", {request:oauthRequest, approve}, accessToken);
    accessToken = undefined;
    location.replace(result.redirect);
  }, "授权请求已失效，请在 WorkBuddy 中重新连接。");
}
el("revoke").onclick = () => action(el("revoke"), async () => {
  const response = await fetch("/api/mcp/oauth/connections", {method:"DELETE",headers:{Authorization:"Bearer "+accessToken},credentials:"omit"});
  if (!response.ok) throw new Error("revoke");
  accessToken = undefined;
  el("decision").hidden = true;
  el("status").textContent = "已撤销 WorkBuddy 对此账号的访问权限。";
}, "未能撤销授权，请重新登录后重试。");
