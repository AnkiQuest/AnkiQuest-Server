(function(){
'use strict';
var aqText=AnkiQuestI18n.t;
var form=document.querySelector<HTMLFormElement>('#login-form')!,field=document.querySelector<HTMLInputElement>('#password')!,status=document.getElementById('login-status')!,button=form.querySelector('button')!;
var accounts=document.getElementById('accounts')!,community=document.querySelector<HTMLDetailsElement>('#community-login')!;
var signinForm=document.querySelector<HTMLFormElement>('#signin-form')!,signupForm=document.querySelector<HTMLFormElement>('#signup-form')!;
var signinTab=document.getElementById('tab-signin')!,signupTab=document.getElementById('tab-signup')!;
function destination(){
  var next=new URLSearchParams(location.search).get('next')||'/';
  if(!next.startsWith('/')||next.startsWith('//')||next.includes('\\')||/[\u0000-\u001f]/.test(next))next='/';
  try{var target=new URL(next,location.origin);if(target.origin!==location.origin||target.pathname==='/login'||target.pathname.startsWith('/auth/'))next='/';}catch(_){next='/';}
  if(!next.includes('#'))next+=location.hash;
  return next;
}
function input(form:HTMLFormElement,name:string){return form.querySelector<HTMLInputElement>(`[name="${name}"]`)!;}
function session(body:unknown,headers:Record<string,string>={}){
  return fetch('/auth/session',{method:'POST',credentials:'same-origin',headers:{'Content-Type':'application/json','X-Ankiquest-CSRF':'1',...headers},body:JSON.stringify(body)});
}
function showTab(signup:boolean){
  signinTab.setAttribute('aria-selected',String(!signup));signupTab.setAttribute('aria-selected',String(signup));
  signinForm.hidden=signup;signupForm.hidden=!signup;
  input(signup?signupForm:signinForm,'user').focus();
}
signinTab.addEventListener('click',function(){showTab(false);});
signupTab.addEventListener('click',function(){showTab(true);});
/** The version of the terms of use a new player accepts, when the server has terms. */
var terms:number|undefined;
var providers:Record<string,string>={google:'Google',github:'GitHub',gitlab:'GitLab'};
async function showProviders(keys:string[]){
  var known=keys.filter(function(key){return key in providers;});
  if(!known.length)return;
  await AnkiQuestI18n.ready;
  var box=document.getElementById('oauth')!;
  box.replaceChildren(...known.map(function(key){
    var link=document.createElement('a');
    link.href='/auth/oauth/'+key+'?next='+encodeURIComponent(destination());
    link.textContent=aqText`Sign in with ${providers[key]}`;
    return link;
  }));
  box.hidden=false;
}
fetch('/auth/status',{credentials:'same-origin'}).then(function(response){return response.json();}).then(function(state:{registration?:boolean;oauth?:string[];terms?:number}){
  if(Array.isArray(state.oauth))showProviders(state.oauth);
  if(!state.registration)return;
  if(state.terms){
    terms=state.terms;
    document.getElementById('signup-terms-field')!.hidden=false;input(signupForm,'terms').required=true;
  }
  accounts.hidden=false;community.open=false;
  var note=document.querySelector<HTMLElement>('.login-note');if(note)note.hidden=true;
  var params=new URLSearchParams(location.search),nested=new URLSearchParams((params.get('next')||'').split('?')[1]||'');
  if(params.get('signup')==='1'||nested.get('signup')==='1')showTab(true);else input(signinForm,'user').focus();
}).catch(function(){});
signinForm.addEventListener('submit',async function(event){
  event.preventDefault();
  var submit=signinForm.querySelector('button')!,message=document.getElementById('signin-status')!;
  submit.disabled=true;await AnkiQuestI18n.ready;message.textContent=aqText("Signing in…");
  var password=input(signinForm,'password'),code=input(signinForm,'code'),codeField=document.getElementById('signin-code-field')!;
  // The code goes only to a server that asked for it; older servers refuse unknown fields.
  var body:Record<string,string>={user:input(signinForm,'user').value.trim().toLowerCase(),password:password.value};
  if(!codeField.hidden&&code.value.trim())body.code=code.value.trim();
  try{
    var response=await session(body);
    if(response.ok){password.value='';location.replace(destination());return;}
    var answer:{second_factor?:boolean}=await response.json().catch(function(){return {};});
    if(answer.second_factor===true){
      // The password was right: keep it and ask for the second factor.
      codeField.hidden=false;code.value='';
      message.textContent=response.status===429?aqText("Too many wrong codes. Try again in 15 minutes."):body.code?aqText("That code is not right."):aqText("Enter the code from your authenticator app.");
      submit.disabled=false;code.focus();return;
    }
    password.value='';codeField.hidden=true;code.value='';
    message.textContent=response.status===429?aqText("Too many attempts. Wait one minute and try again."):response.status===401?aqText("Username or password not recognized."):aqText("Could not sign in. Please try again.");
  }catch(_){message.textContent=aqText("Could not reach the server. Check your connection and try again.");}
  submit.disabled=false;password.focus();
});
/** Asks a new player about the daily reminder, then signs them in. A failed save is said once and never blocks the way on.
 * The hours are those outside the default quiet time. */
function offerReminder(token:string){
  var wanted=document.querySelector<HTMLInputElement>('#signup-remind')!,hour=document.querySelector<HTMLSelectElement>('#signup-remind-hour')!;
  var next=document.querySelector<HTMLButtonElement>('#token-continue')!,message=document.getElementById('signup-remind-status')!,told=false;
  hour.replaceChildren(...Array.from({length:13},function(_,step){var value=step+9;return new Option(String(value).padStart(2,'0')+':00',String(value),value===20,value===20);}));
  wanted.addEventListener('change',function(){document.getElementById('signup-remind-time')!.hidden=!wanted.checked;});
  next.addEventListener('click',async function(){
    next.disabled=true;
    if(wanted.checked&&!told){
      var saved=await fetch('/api/community/reminders/'+encodeURIComponent(document.getElementById('token-user')!.textContent!),{method:'POST',headers:{'Content-Type':'application/json',Authorization:'Bearer '+token},body:JSON.stringify({gentle_daily:true,reminder_hour:Number(hour.value)})}).catch(function(){return null;});
      if(!saved||!saved.ok){told=true;message.textContent=aqText("The reminder could not be saved. You can set it later under Community → Reminders.");next.disabled=false;return;}
    }
    var signedIn=await session({},{Authorization:'Bearer '+token}).catch(function(){return null;});
    location.replace(signedIn&&signedIn.ok?destination():'/login');
  });
}
signupForm.addEventListener('submit',async function(event){
  event.preventDefault();
  var submit=signupForm.querySelector('button')!,message=document.getElementById('signup-status')!;
  submit.disabled=true;await AnkiQuestI18n.ready;message.textContent=aqText("Creating your account…");
  var user=input(signupForm,'user').value.trim().toLowerCase(),password=input(signupForm,'password');
  try{
    var response=await fetch('/api/accounts',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({user:user,password:password.value,display:input(signupForm,'display').value.trim(),device:'Website',public:input(signupForm,'public').checked,terms:terms})});
    password.value='';
    if(response.ok){
      var created:{user:string;token:string}=await response.json();
      document.getElementById('token-server')!.textContent=location.origin;
      document.getElementById('token-user')!.textContent=created.user;
      document.getElementById('token-value')!.textContent=created.token;
      signupForm.hidden=true;signinForm.hidden=true;document.querySelector<HTMLElement>('.login-tabs')!.hidden=true;community.hidden=true;
      var panel=document.getElementById('token-panel')!;panel.hidden=false;
      offerReminder(created.token);
      return;
    }
    message.textContent=response.status===409?aqText("That username is taken."):response.status===429?aqText("Too many new accounts from here. Try again later."):response.status===403?aqText("Sign-ups are closed on this server."):response.status===400?aqText("Check the username and password: usernames are 3 to 32 lowercase letters, digits, - or _, and passwords need at least 10 characters."):aqText("Could not create the account. Please try again.");
  }catch(_){message.textContent=aqText("Could not reach the server. Check your connection and try again.");}
  submit.disabled=false;
});
form.addEventListener('submit',async function(event){
  event.preventDefault();button.disabled=true;
  var password=field.value;field.value='';
  // The status messages are translated; the disabled button prevents a second submit while waiting.
  await AnkiQuestI18n.ready;
  status.textContent=aqText("Signing in…");
  try{
    var response=await session({password:password});
    password='';
    if(response.ok){location.replace(destination());return;}
    status.textContent=response.status===429?aqText("Too many attempts. Wait one minute and try again."):response.status===401?aqText("That password or token was not recognized. Please try again."):aqText("Could not sign in. Please try again.");
  }catch(_){password='';status.textContent=aqText("Could not reach the server. Check your connection and try again.");}
  button.disabled=false;field.focus();
});
})();
