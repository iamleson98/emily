//! The constant PowerShell scripts behind `ui_look` and `ui_act` (Windows UI Automation).
//!
//! Four scripts: [`LOOK_SCRIPT`] (numbered elements of a window, or its menu bar items),
//! [`PROBE_SCRIPT`] (what an action would touch; changes nothing), [`CLICK_SCRIPT`] (click an
//! element or choose a menu item) and [`TYPE_SCRIPT`] (type text or press a key). They share
//! one core (the `core!` macro below). Everything that comes from the model or the screen
//! reaches a script only as an `EMILY_*` environment variable, never as script text. The answer
//! is one line of JSON.
//!
//! The script text goes to PowerShell as base64 of UTF-16 on the command line, which Windows
//! limits to 32,767 characters, so each script must stay under about 11,000 characters (a test
//! checks it). That is why the scripts have no indentation and short names.
//!
//! Environment:
//! - `EMILY_APP`: process or window name ("" = the front window).
//! - `EMILY_MODE` (look): `look` or `menus`; `EMILY_LIMIT`: most elements to return.
//! - `EMILY_OP`: `click`, `type`, `key` or `menu`.
//! - The element to act on: `EMILY_PATH` (comma separated child indexes from the window),
//!   `EMILY_ROLE`, `EMILY_NAME`, `EMILY_DLG` (`1`).
//! - `EMILY_TEXT` (text to type), `EMILY_KEYS` (a SendKeys string), `EMILY_MENU` (`File>Save`).
//!
//! Answers: look `{app, window, dialog, items: [{p, role, label, val, dlg, pw}], scanned,
//! menus?, error?}`; probe, click and type `{app, window, dialog, target?: {role, name, dlg,
//! empty, pw}, focus?: {role, label, secure}, focusSecure?, defaultButton?, done?, error?}`.
//! `role` is the UI Automation control type (`Button`, `Edit`, ...).

/// The core every script starts with: UI Automation setup, window and app lookup, and the
/// breadth-first scan of a window's elements (numbered by their child-index path).
macro_rules! core {
    () => {
        r##"
Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes,System.Windows.Forms,System.Drawing
$T0=[DateTime]::UtcNow
$APPARG=$env:EMILY_APP
$AEC=[System.Windows.Automation.AutomationElement]
$ROOT=$AEC::RootElement
$S_CHILD=[System.Windows.Automation.TreeScope]::Children
$S_DESC=[System.Windows.Automation.TreeScope]::Descendants
$ALLC=[System.Windows.Automation.Condition]::TrueCondition
$P_TYPE=$AEC::ControlTypeProperty
$T_WIN=[System.Windows.Automation.ControlType]::Window
$PAT_WIN=[System.Windows.Automation.WindowPattern]::Pattern
$PAT_VAL=[System.Windows.Automation.ValuePattern]::Pattern
$WALK=[System.Windows.Automation.TreeWalker]::ControlViewWalker
$CR=New-Object System.Windows.Automation.CacheRequest
foreach($pr in @($AEC::NameProperty,$P_TYPE,$AEC::IsEnabledProperty,$AEC::IsPasswordProperty,$AEC::IsOffscreenProperty)){$CR.Add($pr)}
$LEAF='Button','CheckBox','RadioButton','Edit','ComboBox','Hyperlink','Slider','Spinner','Text','Image','ProgressBar','ScrollBar','Thumb','SplitButton','MenuItem','Separator','TitleBar','ToolTip'
$ACT='Button','CheckBox','RadioButton','Edit','Document','ComboBox','SplitButton','Hyperlink','Slider','Spinner','ListItem','DataItem','TreeItem','TabItem'
$TEXTY='Edit','Document','ComboBox'
$PN=@{};$OUT=@{}
function Norm($s){if($null -eq $s){return ''};([string]$s -replace '\s+',' ').Trim().ToLower().Replace('...',[string][char]0x2026)}
function Str($v){if($v -is [string] -or $v -is [int] -or $v -is [double] -or $v -is [bool]){([string]$v -replace '\s+',' ').Trim()}else{''}}
function Cut($s,$n){if($s.Length -gt $n){$s.Substring(0,$n)}else{$s}}
function Over(){([DateTime]::UtcNow - $T0).TotalMilliseconds -gt 8500}
function Cond($prop,$val){New-Object System.Windows.Automation.PropertyCondition -ArgumentList $prop,$val}
function All($el,$scope,$cond){foreach($x in $el.FindAll($scope,$cond)){$x}}
function Kids($el){
$h=$CR.Activate()
try{$c=$el.FindAll($S_CHILD,$ALLC)}finally{$h.Dispose()}
foreach($e in $c){$e}
}
function RoleOf($e){$e.Cached.ControlType.ProgrammaticName -replace '^ControlType\.',''}
function Label($e,$role){
$n=Str ($e.Cached.Name)
if($n -or ($ACT -notcontains $role)){return $n}
try{$l=$e.Current.LabeledBy;if($l){$n=Str ($l.Current.Name)}}catch{}
if(-not $n){try{$n=Str ($e.Current.HelpText)}catch{}}
return $n
}
function ProcName($id){
if(-not $PN.ContainsKey($id)){$n='';try{$n=(Get-Process -Id $id -ErrorAction Stop).ProcessName}catch{};$PN[$id]=$n}
$PN[$id]
}
function AppOf($w){
$n=ProcName ($w.Current.ProcessId)
if($n -eq 'ApplicationFrameHost'){try{$cw=$w.FindFirst($S_DESC,(Cond ($AEC::ClassNameProperty) 'Windows.UI.Core.CoreWindow'));if($cw){$n2=ProcName ($cw.Current.ProcessId);if($n2){$n=$n2}}}catch{}}
return $n
}
function TopWins(){foreach($w in $ROOT.FindAll($S_CHILD,(Cond $P_TYPE $T_WIN))){$w}}
function FrontWin(){
$e=$null
try{$e=$AEC::FocusedElement}catch{}
$n=0
while($e -and $n -lt 80){
$par=$WALK.GetParent($e)
if(-not $par){break}
if([System.Windows.Automation.Automation]::Compare($par,$ROOT)){return $e}
$e=$par;$n++
}
foreach($w in (TopWins)){try{if($w.Current.Name -and (-not $w.Current.IsOffscreen) -and (@('Shell_TrayWnd','Progman','WorkerW') -notcontains $w.Current.ClassName)){return $w}}catch{}}
return $null
}
function Pick($want){
if(-not $want){$w=FrontWin;if(-not $w){return $null};return @{win=$w;app=(AppOf $w)}}
$q=Norm $want
$all=@()
foreach($w in (TopWins)){$t='';try{$t=Str ($w.Current.Name)}catch{};if(-not $t){continue};$all+=@{win=$w;app=(AppOf $w);title=$t}}
$exact=@($all|Where-Object{(Norm $_.app) -eq $q})
if($exact.Count -gt 0){return $exact[0]}
$sub=@($all|Where-Object{(Norm $_.app).Contains($q) -or (Norm $_.title).Contains($q)})
$apps=@($sub|ForEach-Object{$_.app}|Sort-Object -Unique)
if($apps.Count -eq 1){return $sub[0]}
return $null
}
function WinInfo($w){
$d=$false
try{if($w.Current.ClassName -eq '#32770'){$d=$true}}catch{}
try{if($w.GetCurrentPattern($PAT_WIN).Current.IsModal){$d=$true}}catch{}
return @{title=(Str ($w.Current.Name));dialog=$d}
}
function Scan($win,$dlg0,$keep,$limit){
$found=New-Object System.Collections.ArrayList
$scanned=0
$queue=@(@{el=$win;p=@();dlg=$dlg0;depth=0})
while($queue.Count -gt 0 -and $found.Count -lt $limit -and $scanned -lt 600 -and (-not (Over))){
$next=New-Object System.Collections.ArrayList
foreach($q in $queue){
if($found.Count -ge $limit -or $scanned -ge 600 -or (Over)){break}
$kids=@();try{$kids=@(Kids ($q.el))}catch{}
for($i=0;$i -lt $kids.Count;$i++){
$c=$kids[$i];$scanned++
try{$role=RoleOf $c;$name=Label $c $role;$en=$c.Cached.IsEnabled;$pw=$c.Cached.IsPassword;$off=$c.Cached.IsOffscreen}catch{continue}
$dlg=($q.dlg -or ($role -eq 'Window'))
$p2=@($q.p)+$i
$it=@{el=$c;p=$p2;role=$role;label=$name;en=$en;pw=$pw;off=$off;dlg=$dlg}
if(& $keep $it){[void]$found.Add($it)}
if(($LEAF -notcontains $role) -and $q.depth -lt 12){[void]$next.Add(@{el=$c;p=$p2;dlg=$dlg;depth=($q.depth+1)})}
}
}
$queue=$next.ToArray()
}
return @{found=$found;scanned=$scanned}
}
"##
    };
}

/// Submenu items of an expanded menu item (the popup may be a window of its own).
macro_rules! submenu {
    () => {
        r##"
$T_MI=[System.Windows.Automation.ControlType]::MenuItem
$T_MB=[System.Windows.Automation.ControlType]::MenuBar
$PAT_EXP=[System.Windows.Automation.ExpandCollapsePattern]::Pattern
function SubMenu($item){
$r=@(All $item $S_DESC (Cond $P_TYPE $T_MI))
if($r.Count -eq 0){
foreach($w in (All $ROOT $S_CHILD $ALLC)){
$cls='';$ty=''
try{$cls=$w.Current.ClassName;$ty=$w.Current.ControlType.ProgrammaticName}catch{}
if($cls -eq '#32768' -or $ty -eq 'ControlType.Menu'){$r=@(All $w $S_DESC (Cond $P_TYPE $T_MI));if($r.Count -gt 0){break}}
}
}
return $r
}
"##
    };
}

/// Find the element an action is aimed at: by the stored path (checked against role and name),
/// else by name.
macro_rules! target {
    () => {
        r##"
$NAME=$env:EMILY_NAME;$ROLE=$env:EMILY_ROLE;$DLG=($env:EMILY_DLG -eq '1')
$TPATH=@();if($env:EMILY_PATH){$TPATH=@($env:EMILY_PATH.Split(',')|ForEach-Object{[int]$_})}
function IsEmpty($el){try{$v=$el.GetCurrentPattern($PAT_VAL).Current;return ([string]::IsNullOrEmpty($v.Value) -and (-not $v.IsReadOnly))}catch{return $false}}
function Resolve($win,$dlg0){
if($TPATH.Count -gt 0){
try{
$el=$win
foreach($i in $TPATH){$k=@(Kids ($el));$el=$k[$i]}
$role=RoleOf $el;$lab=Label $el $role
if($role -eq $ROLE -and (Norm $lab) -eq (Norm $NAME)){return @{el=$el;role=$role;name=$lab;dlg=($DLG -or $dlg0);pw=$el.Cached.IsPassword;empty=(IsEmpty $el)}}
}catch{}
}
$want=Norm $NAME
if(-not $want){return @{error='not_found'}}
$r=Scan $win $dlg0 {param($it) $it.en -and (-not $it.off) -and $it.label -and (($ACT -contains $it.role) -or $it.role -eq 'MenuItem') -and (Norm $it.label).Contains($want)} 8
$exact=@($r.found|Where-Object{(Norm $_.label) -eq $want})
if($exact.Count -gt 0){$pick=$exact}else{$pick=@($r.found)}
if($pick.Count -eq 0){return @{error='not_found'}}
if($pick.Count -gt 1){return @{error='ambiguous'}}
$x=$pick[0]
return @{el=$x.el;role=$x.role;name=$x.label;dlg=$x.dlg;pw=$x.pw;empty=(IsEmpty $x.el)}
}
function NormM($s){Norm ((([string]$s) -split [char]9)[0] -replace '&','')}
$MENUNAMES=@();if($env:EMILY_MENU){$MENUNAMES=@($env:EMILY_MENU.Split('>')|ForEach-Object{$_.Trim()}|Where-Object{$_})}
"##
    };
}

/// Bring the window to the front (and restore it when minimised) before keys or clicks.
macro_rules! front {
    () => {
        r##"
$W32='[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h); [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int n); [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h); [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint x, uint y, uint d, UIntPtr e); [DllImport("user32.dll")] public static extern void keybd_event(byte v, byte s, uint f, UIntPtr e);'
function Front($w){
try{
$h=[IntPtr][int]$w.Current.NativeWindowHandle
if([Emily.W32]::IsIconic($h)){[void][Emily.W32]::ShowWindow($h,9)}
[Emily.W32]::keybd_event(0x10,0,0,[UIntPtr]::Zero)
[Emily.W32]::keybd_event(0x10,0,2,[UIntPtr]::Zero)
[void][Emily.W32]::SetForegroundWindow($h)
}catch{}
Start-Sleep -Milliseconds 250
}
function ToFront($win){
Add-Type -Namespace Emily -Name W32 -MemberDefinition $W32
$fw=FrontWin
if((-not $fw) -or (-not [System.Windows.Automation.Automation]::Compare($fw,$win))){Front $win}
}
"##
    };
}

/// `ui_look`. Env: `EMILY_APP`, `EMILY_MODE` (`look` or `menus`), `EMILY_LIMIT`.
pub(super) const LOOK_SCRIPT: &str = concat!(
    core!(),
    submenu!(),
    r##"
$MODE=$env:EMILY_MODE
function ValOf($el,$role){
try{
if($role -eq 'CheckBox'){$s=[string]($el.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Current.ToggleState);if($s -eq 'On'){return '1'}elseif($s -eq 'Off'){return '0'}else{return ''}}
if(@('RadioButton','TabItem','ListItem','DataItem','TreeItem') -contains $role){if($el.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern).Current.IsSelected){return '1'}else{return '0'}}
if($role -eq 'Slider' -or $role -eq 'Spinner'){return [string]($el.GetCurrentPattern([System.Windows.Automation.RangeValuePattern]::Pattern).Current.Value)}
if($TEXTY -contains $role){return (Cut (Str ($el.GetCurrentPattern($PAT_VAL).Current.Value)) 200)}
}catch{}
return ''
}
$KEEP_LOOK={param($it) $it.en -and (-not $it.off) -and $it.label -and (($ACT -contains $it.role) -or ($it.dlg -and $it.role -eq 'Text' -and $it.label.Length -le 200))}
function MenuList($win){
$mb=$win.FindFirst($S_DESC,(Cond $P_TYPE $T_MB))
if(-not $mb){return}
$n=0
foreach($top in @(All $mb $S_CHILD (Cond $P_TYPE $T_MI))){
if($n -ge 150 -or (Over)){break}
$t=Str ($top.Current.Name)
if((-not $t) -or $t -eq 'System'){continue}
try{
$ec=$top.GetCurrentPattern($PAT_EXP)
$ec.Expand()
Start-Sleep -Milliseconds 200
foreach($s in @(SubMenu $top)){
$sn=Str ($s.Current.Name)
if($sn -and $s.Current.IsEnabled -and $n -lt 150){$n++;($t+' > '+$sn)}
}
try{$ec.Collapse()}catch{}
}catch{}
}
}
$f=Pick $APPARG
if(-not $f){$OUT.error=$(if($APPARG){'that app is not running or has no window open'}else{'no frontmost app'})}
else{
$win=$f.win;$info=WinInfo $win
$OUT.app=$f.app;$OUT.window=$info.title;$OUT.dialog=$info.dialog
if($MODE -eq 'menus'){$OUT.menus=@(MenuList $win)}
else{
$limit=60;if($env:EMILY_LIMIT){$limit=[int]$env:EMILY_LIMIT}
$r=Scan $win $info.dialog $KEEP_LOOK $limit
$items=@()
foreach($x in $r.found){
$v='';if(-not $x.pw){$v=ValOf $x.el $x.role}
$items+=@{p=$x.p;role=$x.role;label=(Cut $x.label 300);val=$v;dlg=$x.dlg;pw=$x.pw}
}
$OUT.items=$items;$OUT.scanned=$r.scanned
}
}
$OUT|ConvertTo-Json -Compress -Depth 6
"##
);

/// `ui_act`, first step: what the action would touch. Changes nothing. Env: `EMILY_APP`,
/// `EMILY_OP` and the target or menu path.
pub(super) const PROBE_SCRIPT: &str = concat!(
    core!(),
    target!(),
    r##"
$OP=$env:EMILY_OP
$T_MB=[System.Windows.Automation.ControlType]::MenuBar
$T_MI=[System.Windows.Automation.ControlType]::MenuItem
$T_BTN=[System.Windows.Automation.ControlType]::Button
function FocusIn($win){
$f=$null
try{$f=$AEC::FocusedElement}catch{}
$e=$f;$n=0
while($e -and $n -lt 80){
if([System.Windows.Automation.Automation]::Compare($e,$win)){return $f}
$e=$WALK.GetParent($e);$n++
}
return $null
}
function DefBtn($win){
try{
$c=New-Object System.Windows.Automation.AndCondition -ArgumentList (Cond $P_TYPE $T_BTN),(Cond ($AEC::AutomationIdProperty) '1')
$b=$win.FindFirst($S_DESC,$c)
if($b){return (Str ($b.Current.Name))}
}catch{}
return ''
}
function MenuTop($win){
$mb=$win.FindFirst($S_DESC,(Cond $P_TYPE $T_MB))
if(-not $mb){return 'this app has no menu bar'}
$want=NormM $MENUNAMES[0]
foreach($c in @(All $mb $S_CHILD (Cond $P_TYPE $T_MI))){
if((NormM ($c.Current.Name)) -eq $want){if($c.Current.IsEnabled){return ''}else{return ('menu item "'+$MENUNAMES[0]+'" is disabled')}}
}
return ('no menu item "'+$MENUNAMES[0]+'"')
}
$f=Pick $APPARG
if(-not $f){$OUT.error=$(if($APPARG){'that app is not running or has no window open'}else{'no frontmost app'})}
else{
$win=$f.win;$info=WinInfo $win
$OUT.app=$f.app;$OUT.window=$info.title;$OUT.dialog=$info.dialog
$target=$null
if($OP -eq 'click' -or ($OP -eq 'type' -and ($TPATH.Count -gt 0 -or $NAME))){
$r=Resolve $win $info.dialog
if($r.error){$OUT.error=$r.error}
else{$target=$r;$OUT.target=@{role=$r.role;name=$r.name;dlg=$r.dlg;empty=$r.empty;pw=$r.pw}}
}
if((-not $OUT.error) -and $OP -eq 'menu'){$why=MenuTop $win;if($why){$OUT.error='menu:'+$why}}
if(-not $OUT.error){
if(($OP -eq 'type' -or $OP -eq 'key') -and (-not $target)){
$fe=FocusIn $win
if($fe){
$lab='';try{$lab=Str ($fe.Current.Name);if(-not $lab){$lab=Str ($fe.Current.HelpText)}}catch{}
$sec=$false;try{$sec=[bool]$fe.Current.IsPassword}catch{}
$OUT.focus=@{role=($fe.Current.ControlType.ProgrammaticName -replace '^ControlType\.','');label=$lab;secure=$sec}
$OUT.focusSecure=$sec
}
}
if($OP -eq 'key' -and $info.dialog){$OUT.defaultButton=DefBtn $win}
}
}
$OUT|ConvertTo-Json -Compress -Depth 6
"##
);

/// `ui_act`, click or menu step. Env: `EMILY_APP`, `EMILY_OP` (`click` or `menu`) and the target
/// or menu path.
pub(super) const CLICK_SCRIPT: &str = concat!(
    core!(),
    submenu!(),
    target!(),
    front!(),
    r##"
$OP=$env:EMILY_OP
function AsyncCall($p,$m){
$ps=[PowerShell]::Create()
[void]$ps.AddScript('param($p, $m) $p.$m()').AddArgument($p).AddArgument($m)
$ar=$ps.BeginInvoke()
if($ar.AsyncWaitHandle.WaitOne(2500)){
[void]$ps.EndInvoke($ar)
if($ps.HadErrors){throw ($ps.Streams.Error[0].ToString())}
$ps.Dispose()
}
}
function MouseClick($el){
$pt=$el.GetClickablePoint()
[System.Windows.Forms.Cursor]::Position=New-Object System.Drawing.Point -ArgumentList ([int]$pt.X),([int]$pt.Y)
Start-Sleep -Milliseconds 50
[Emily.W32]::mouse_event(2,0,0,0,[UIntPtr]::Zero)
[Emily.W32]::mouse_event(4,0,0,0,[UIntPtr]::Zero)
}
function Click($el,$role){
if($role -eq 'Edit' -or $role -eq 'Document'){$el.SetFocus();return}
$p=$null
try{$p=$el.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)}catch{$p=$null}
if($p){AsyncCall $p 'Invoke';return}
try{$p=$el.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)}catch{$p=$null}
if($p){AsyncCall $p 'Toggle';return}
try{$p=$el.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern)}catch{$p=$null}
if($p){AsyncCall $p 'Select';return}
try{$p=$el.GetCurrentPattern($PAT_EXP)}catch{$p=$null}
if($p){if([string]($p.Current.ExpandCollapseState) -eq 'Collapsed'){AsyncCall $p 'Expand'}else{AsyncCall $p 'Collapse'};return}
MouseClick $el
}
function MenuWalk($win){
$mb=$win.FindFirst($S_DESC,(Cond $P_TYPE $T_MB))
if(-not $mb){return 'this app has no menu bar'}
$cur=$null
for($k=0;$k -lt $MENUNAMES.Count;$k++){
$want=NormM $MENUNAMES[$k]
if($k -eq 0){$cands=@(All $mb $S_CHILD (Cond $P_TYPE $T_MI))}else{$cands=@(SubMenu $cur)}
$hit=$null
foreach($c in $cands){if((NormM ($c.Current.Name)) -eq $want){$hit=$c;break}}
if(-not $hit){return ('no menu item "'+$MENUNAMES[$k]+'"')}
if(-not $hit.Current.IsEnabled){return ('menu item "'+$MENUNAMES[$k]+'" is disabled')}
$cur=$hit
if($k -lt ($MENUNAMES.Count - 1)){$cur.GetCurrentPattern($PAT_EXP).Expand();Start-Sleep -Milliseconds 250}
}
Click $cur 'MenuItem'
return ''
}
$f=Pick $APPARG
if(-not $f){$OUT.error=$(if($APPARG){'that app is not running or has no window open'}else{'no frontmost app'})}
else{
$win=$f.win;$info=WinInfo $win
$OUT.app=$f.app;$OUT.window=$info.title;$OUT.dialog=$info.dialog
if($OP -eq 'click'){
$r=Resolve $win $info.dialog
if($r.error){$OUT.error=$r.error}
else{$OUT.target=@{role=$r.role;name=$r.name;dlg=$r.dlg;empty=$r.empty;pw=$r.pw};ToFront $win;Click $r.el $r.role;$OUT.done=$true}
}
elseif($OP -eq 'menu'){
ToFront $win
$why=MenuWalk $win
if($why){$OUT.error='menu:'+$why}else{$OUT.done=$true}
}
}
$OUT|ConvertTo-Json -Compress -Depth 6
"##
);

/// `ui_act`, type or key step. Env: `EMILY_APP`, `EMILY_OP` (`type` or `key`), `EMILY_TEXT` or
/// `EMILY_KEYS`, and the target for `type`.
pub(super) const TYPE_SCRIPT: &str = concat!(
    core!(),
    target!(),
    front!(),
    r##"
$OP=$env:EMILY_OP;$TEXT=$env:EMILY_TEXT;$KEYS=$env:EMILY_KEYS
function EscKeys($s){
$sb=New-Object System.Text.StringBuilder
foreach($ch in $s.ToCharArray()){
if('+^%~(){}[]'.IndexOf($ch) -ge 0){[void]$sb.Append('{').Append($ch).Append('}')}else{[void]$sb.Append($ch)}
}
$sb.ToString()
}
$f=Pick $APPARG
if(-not $f){$OUT.error=$(if($APPARG){'that app is not running or has no window open'}else{'no frontmost app'})}
else{
$win=$f.win;$info=WinInfo $win
$OUT.app=$f.app;$OUT.window=$info.title;$OUT.dialog=$info.dialog
$target=$null
if($OP -eq 'type' -and ($TPATH.Count -gt 0 -or $NAME)){
$r=Resolve $win $info.dialog
if($r.error){$OUT.error=$r.error}else{$target=$r;$OUT.target=@{role=$r.role;name=$r.name;dlg=$r.dlg;empty=$r.empty;pw=$r.pw}}
}
if((-not $OUT.error) -and $target -and (($TEXTY -notcontains $target.role) -or $target.pw)){$OUT.error='not_text'}
if(-not $OUT.error){
ToFront $win
if($OP -eq 'key'){[System.Windows.Forms.SendKeys]::SendWait($KEYS)}
else{
if($target){
try{$target.el.SetFocus()}catch{}
if($target.empty){try{$target.el.GetCurrentPattern($PAT_VAL).SetValue($TEXT);$OUT.done=$true}catch{}}
if(-not $OUT.done){Start-Sleep -Milliseconds 100;[System.Windows.Forms.SendKeys]::SendWait((EscKeys $TEXT))}
}
else{[System.Windows.Forms.SendKeys]::SendWait((EscKeys $TEXT))}
}
$OUT.done=$true
}
}
$OUT|ConvertTo-Json -Compress -Depth 6
"##
);

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [(&str, &str); 4] = [
        ("look", LOOK_SCRIPT),
        ("probe", PROBE_SCRIPT),
        ("click", CLICK_SCRIPT),
        ("type", TYPE_SCRIPT),
    ];

    /// The command line of a started process is limited to 32,767 characters; a script goes
    /// there as base64 of UTF-16 (2 bytes per character, 4 characters per 3 bytes) after a short
    /// preamble, next to the path of powershell.exe and its switches.
    #[test]
    fn every_script_fits_on_a_command_line() {
        for (name, script) in ALL {
            let chars = script.encode_utf16().count();
            let encoded = (chars + 400) * 2 * 4 / 3;
            assert!(
                encoded < 31_500,
                "{name} is too long: {chars} characters, {encoded} encoded"
            );
        }
    }

    /// Values from the model or the screen reach the scripts only as `EMILY_*` variables.
    #[test]
    fn scripts_read_their_input_from_the_environment() {
        for (name, script) in ALL {
            assert!(script.contains("$env:EMILY_APP"), "{name}");
            assert!(!script.contains("Invoke-Expression"), "{name}");
            assert!(!script.contains("iex "), "{name}");
        }
        for var in ["MODE", "LIMIT"] {
            assert!(LOOK_SCRIPT.contains(&format!("$env:EMILY_{var}")), "{var}");
        }
        for var in ["OP", "PATH", "ROLE", "NAME", "DLG", "MENU"] {
            for (name, script) in &ALL[1..3] {
                assert!(
                    script.contains(&format!("$env:EMILY_{var}")),
                    "{name} {var}"
                );
            }
        }
        assert!(TYPE_SCRIPT.contains("$env:EMILY_TEXT"));
        assert!(TYPE_SCRIPT.contains("$env:EMILY_KEYS"));
    }

    /// The control types the script treats as actionable are the ones the Rust side knows.
    #[test]
    fn the_script_and_the_role_table_agree() {
        let act_line = LOOK_SCRIPT
            .lines()
            .find(|l| l.starts_with("$ACT="))
            .expect("the ACT list");
        let in_script: Vec<&str> = act_line["$ACT=".len()..]
            .split(',')
            .map(|r| r.trim_matches('\''))
            .collect();
        let mut in_rust: Vec<&str> = super::super::policy::actionable_roles();
        let mut in_script_sorted = in_script.clone();
        in_rust.sort_unstable();
        in_script_sorted.sort_unstable();
        assert_eq!(in_rust, in_script_sorted);
        let texty = LOOK_SCRIPT
            .lines()
            .find(|l| l.starts_with("$TEXTY="))
            .expect("the TEXTY list");
        let mut texty_script: Vec<&str> = texty["$TEXTY=".len()..]
            .split(',')
            .map(|r| r.trim_matches('\''))
            .collect();
        let mut texty_rust = super::super::policy::text_roles();
        texty_script.sort_unstable();
        texty_rust.sort_unstable();
        assert_eq!(texty_script, texty_rust);
    }
}
