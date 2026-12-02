package controller

import (
 "crypto/sha256"
 "crypto/subtle"
 "encoding/hex"
 "net/http"
 "os"
 "strings"

 "crypto/rand"
 "github.com/gorilla/securecookie"
 "github.com/google/uuid"
 "github.com/mhsanaei/3x-ui/v3/internal/web/service"
 "github.com/gin-gonic/gin"
 "github.com/mhsanaei/3x-ui/v3/internal/database"
 "github.com/mhsanaei/3x-ui/v3/internal/database/model"
 "github.com/mhsanaei/3x-ui/v3/internal/web/middleware"
)

func (a *delegatedController) registerRestrictedOwner(g *gin.RouterGroup) {
 for _, path := range []string{"/owner", "/restricted-owner"} {
  a.registerOwnerPath(g, path)
 }
}

func (a *delegatedController) registerOwnerPath(g *gin.RouterGroup, path string) {
 const cookieName = "xui_owner"
 const lifetime = 8*60*60
 cookiePath := func(c *gin.Context) string { return c.GetString("base_path")+"owner/" }
 public := g.Group(path, func(c *gin.Context) {
  c.Header("Cache-Control","no-store")
  c.Set("restrictedOwner",true)
  key,err:=os.ReadFile("/etc/x-ui-restricted-owner/password.sha256")
  digest,errDecode:=hex.DecodeString(strings.TrimSpace(string(key)))
  if err!=nil || errDecode!=nil || len(digest)!=sha256.Size { c.AbortWithStatus(404); return }
  c.Set("ownerDigest",digest)
 })
 codec := func(c *gin.Context) *securecookie.SecureCookie {
  key:=sha256.Sum256(append([]byte("owner-session-v1:"),c.MustGet("ownerDigest").([]byte)...))
  return securecookie.New(key[:],nil).MaxAge(lifetime)
 }
 public.POST("/login",middleware.MaxBodyBytes(16<<10),middleware.CSRFMiddleware(getRemoteIp),func(c *gin.Context){
  remote:=getRemoteIp(c)
  username:=c.PostForm("username")
  if _,allowed:=defaultLoginLimiter.allow(remote,"restricted-owner");!allowed {pureJsonMsg(c,429,false,"Too many login attempts");return}
  password:=sha256.Sum256([]byte(c.PostForm("password")))
  if (username!="owner" && username!="restricted-owner") || subtle.ConstantTimeCompare(password[:],c.MustGet("ownerDigest").([]byte))!=1 {
   defaultLoginLimiter.registerFailure(remote,"restricted-owner")
   pureJsonMsg(c,200,false,I18nWeb(c,"pages.login.toasts.wrongUsernameOrPassword"));return
  }
  var nonce [32]byte
  if _,err:=rand.Read(nonce[:]);err!=nil {c.AbortWithStatus(500);return}
  value,err:=codec(c).Encode(cookieName,hex.EncodeToString(nonce[:]))
  if err!=nil {c.AbortWithStatus(500);return}
  defaultLoginLimiter.registerSuccess(remote,"restricted-owner")
  c.SetSameSite(http.SameSiteStrictMode)
  c.SetCookie(cookieName,value,lifetime,cookiePath(c),"",c.Request.TLS!=nil,true)
  jsonObj(c,nil,nil)
 })
 root:=public.Group("",func(c *gin.Context){
  if path!="/owner" && c.Request.Method=="GET" {c.Redirect(302,cookiePath(c));c.Abort();return}
  value,err:=c.Cookie(cookieName)
  var token string
  if err==nil && codec(c).Decode(cookieName,value,&token)==nil && len(token)==64 {
   c.Set("restrictedForm",token);return
  }
  if c.Request.Method=="GET" {
   switch strings.TrimPrefix(c.FullPath(),public.BasePath()) {
   case "/", "/clients","/inbounds","/admins","/admins-reports":
    serveDistPage(c,"login.html");c.Abort();return
   }
  }
  c.AbortWithStatus(http.StatusUnauthorized)
 })
 page := func(c *gin.Context) {
  if path != "/owner" { c.Redirect(http.StatusTemporaryRedirect, c.GetString("base_path")+"owner/"); return }
  serveDistPage(c,"index.html")
 }
 root.GET("/", page)
 root.GET("/inbounds", page)
 root.GET("/clients", page)
 root.GET("/api/inbounds", a.ownerInbounds)
 root.GET("/api/inbounds/list/slim", a.ownerInbounds)
 root.GET("/api/inbounds/options", a.ownerInbounds)
 root.GET("/admins", page)
 root.GET("/admins-reports", page)
 root.GET("/api/server/status", (&ServerController{}).status)
 root.POST("/api/setting/defaultSettings", a.panelDefaults)
 root.GET("/api/csrf-token",func(c *gin.Context){ jsonObj(c,c.GetString("restrictedForm"),nil) })
 root.GET("/delegated-admins/data",func(c *gin.Context) {
  var admins []delegatedAccountSummary
  var groups []model.DelegatedGroup
  db := database.GetDB()
  if db.Model(&model.DelegatedAdmin{}).Select("id, username, group_id, enabled, quota_bytes, used_bytes").Order("id").Find(&admins).Error != nil ||
   db.Select("id, name").Order("id").Find(&groups).Error != nil { c.AbortWithStatus(500); return }
  jsonObj(c,gin.H{"accounts":admins,"groups":groups},nil)
 })
 csrf := func(c *gin.Context) {
  token := c.GetHeader("X-CSRF-Token")
  if token == "" { token = c.PostForm("csrf") }
  if subtle.ConstantTimeCompare([]byte(token),[]byte(c.GetString("restrictedForm"))) != 1 {
   c.AbortWithStatus(http.StatusForbidden); return
  }
  c.Next()
 }
 root.POST("/logout",csrf,func(c *gin.Context){
  c.SetCookie(cookieName,"",-1,cookiePath(c),"",c.Request.TLS!=nil,true)
  jsonObj(c,nil,nil)
 })
 root.POST("/account",middleware.MaxBodyBytes(16<<10),csrf,a.saveAdmin)
 root.POST("/delegated-admins/account",middleware.MaxBodyBytes(16<<10),csrf,a.saveAdmin)
 root.POST("/api/clients/add",middleware.MaxBodyBytes(16<<10),csrf,a.ownerCreateClient)
}

func (a *delegatedController) ownerInbounds(c *gin.Context) {
 var rows = []struct {
  ID int `json:"id"`
  Remark string `json:"remark"`
  Tag string `json:"tag"`
  Protocol string `json:"protocol"`
  Port int `json:"port"`
  Enable bool `json:"enable"`
  Total int64 `json:"total"`
  Up int64 `json:"up"`
  Down int64 `json:"down"`
 }{}
 err := database.GetDB().Model(&model.Inbound{}).Select("id, remark, tag, protocol, port, enable, up, down, total").Order("id").Scan(&rows).Error
 jsonObj(c, rows, err)
}

func (a *delegatedController) ownerCreateClient(c *gin.Context) {
 var body struct {
  Email string
  Client *struct { Comment string; TotalGB int64; ExpiryTime int64; Enable bool }
  InboundIds []int
  TotalGB int64
  ExpiryTime int64
 }
 err := c.ShouldBindJSON(&body)
 enabled := true
 if body.Client != nil { body.Email=body.Client.Comment; body.TotalGB=body.Client.TotalGB; body.ExpiryTime=body.Client.ExpiryTime; enabled=body.Client.Enable }
 if err != nil || len(body.InboundIds)==0 || len(body.InboundIds)>maxDelegatedInbounds ||
  len(strings.TrimSpace(body.Email))==0 || len(body.Email)>128 || body.TotalGB<0 || body.TotalGB>maxDelegatedClientQuota || body.ExpiryTime<0 || body.ExpiryTime>maxDelegatedExpiry {
  pureJsonMsg(c,400,false,"Invalid client name, inbound selection, quota or expiry.")
  return
 }
 client := model.Client{Email:strings.TrimSpace(body.Email),Enable:enabled,SubID:uuid.NewString(),TotalGB:body.TotalGB,ExpiryTime:body.ExpiryTime}
 payload := service.ClientCreatePayload{Client:client,InboundIds:body.InboundIds}
 restart,err := a.clients.Create(&a.inbounds,&payload)
 if restart { a.xray.SetToNeedRestart() }
 if err!=nil { jsonObj(c,nil,err); return }
 uri,_ := (&service.SettingService{}).StandardSubscriptionURI(c.Request.Host)
 if uri!="" { uri+=client.SubID }
 jsonObj(c,gin.H{"subscriptionUrl":uri},nil)
}
