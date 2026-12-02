package controller

import (
 "crypto/sha256"
 "crypto/subtle"
 "encoding/hex"
 "net/http"
 "os"
 "strings"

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
 save := func(c *gin.Context) {
  token := c.GetHeader("X-CSRF-Token")
  if token == "" { token = c.PostForm("csrf") }
  if subtle.ConstantTimeCompare([]byte(token),[]byte(c.GetString("restrictedForm"))) != 1 {
   c.AbortWithStatus(http.StatusForbidden); return
  }
  a.saveAdmin(c)
 }
 root.POST("/account",middleware.MaxBodyBytes(16<<10),save)
 root.POST("/delegated-admins/account",middleware.MaxBodyBytes(16<<10),save)
}
