package controller

import (
 "crypto/sha256"
 "crypto/subtle"
 "encoding/hex"
 "net/http"
 "os"
 "strings"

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
 root := g.Group(path, func(c *gin.Context) {
  c.Header("Cache-Control","no-store")
  stored, err := os.ReadFile("/etc/x-ui-restricted-owner/password.sha256")
  if err != nil { c.AbortWithStatus(http.StatusNotFound); return }
  user, pass, ok := c.Request.BasicAuth()
  digest := sha256.Sum256([]byte(pass))
  if !ok || (user != "owner" && user != "restricted-owner") || subtle.ConstantTimeCompare([]byte(strings.TrimSpace(string(stored))), []byte(hex.EncodeToString(digest[:]))) != 1 {
   c.Header("WWW-Authenticate", `Basic realm="Owner", charset="UTF-8"`)
   c.AbortWithStatus(http.StatusUnauthorized); return
  }
  token := sha256.Sum256([]byte("restricted-owner-form:"+pass))
  c.Set("restrictedForm",hex.EncodeToString(token[:]))
  c.Set("restrictedOwner",true)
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
