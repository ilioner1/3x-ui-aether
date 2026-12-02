package controller

import (
 "crypto/sha256"
 "crypto/subtle"
 "encoding/hex"
 "html/template"
 "net/http"
 "os"
 "strings"

 "github.com/gin-gonic/gin"
 "github.com/mhsanaei/3x-ui/v3/internal/database"
 "github.com/mhsanaei/3x-ui/v3/internal/database/model"
 "github.com/mhsanaei/3x-ui/v3/internal/web/middleware"
)

var restrictedPage = template.Must(template.New("accounts").Parse(`<!doctype html><html lang="fa" dir="rtl"><meta charset="utf-8"><title>مدیریت نماینده‌ها</title><h1>مدیریت نماینده‌ها</h1>
<table><tr><th>شناسه</th><th>نماینده</th><th>گروه</th><th>سقف (بایت)</th><th>مصرف (بایت)</th><th>فعال</th></tr>{{range .Admins}}<tr><td>{{.ID}}</td><td>{{.Username}}</td><td>{{.GroupID}}</td><td>{{.QuotaBytes}}</td><td>{{.UsedBytes}}</td><td>{{.Enabled}}</td></tr>{{end}}</table>
<form method="post" action="account"><input type="hidden" name="csrf" value="{{.Token}}">
<p><label>شناسه برای ویرایش (برای ساخت خالی بگذار) <input name="id" type="number" min="1"></label></p>
<p><label>نام کاربری <input name="username" required></label></p>
<p><label>رمز نماینده (در ویرایش اختیاری) <input name="password" type="password" autocomplete="new-password"></label></p>
<p><label>گروه <select name="group" required>{{range .Groups}}<option value="{{.ID}}">{{.Name}}</option>{{end}}</select></label></p>
<p><label>سقف حجم به گیگابایت <input name="quota" type="number" min="1" max="1000000" required></label></p>
<label><input name="enable" type="checkbox" value="1" checked>فعال</label> <button>ذخیره</button></form></html>`))

func (a *delegatedController) registerRestrictedOwner(g *gin.RouterGroup) {
 for _, path := range []string{"/owner", "/restricted-owner"} {
  a.registerOwnerPath(g, path)
 }
}

func (a *delegatedController) registerOwnerPath(g *gin.RouterGroup, path string) {
 root := g.Group(path, func(c *gin.Context) {
  c.Header("Cache-Control","no-store")
  c.Header("Content-Security-Policy","default-src 'none'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'")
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
 root.GET("/",func(c *gin.Context) {
  var admins []delegatedAccountSummary
  var groups []model.DelegatedGroup
  db := database.GetDB()
  if db.Model(&model.DelegatedAdmin{}).Select("id, username, group_id, enabled, quota_bytes, used_bytes").Order("id").Find(&admins).Error != nil ||
   db.Select("id, name").Order("id").Find(&groups).Error != nil { c.AbortWithStatus(500); return }
  c.Header("Content-Type","text/html; charset=utf-8")
  _ = restrictedPage.Execute(c.Writer, gin.H{"Admins":admins,"Groups":groups,"Token":c.GetString("restrictedForm")})
 })
 root.POST("/account",middleware.MaxBodyBytes(16<<10),func(c *gin.Context) {
  if subtle.ConstantTimeCompare([]byte(c.PostForm("csrf")),[]byte(c.GetString("restrictedForm"))) != 1 {
   c.AbortWithStatus(http.StatusForbidden); return
  }
  a.saveAdmin(c)
 })
}
