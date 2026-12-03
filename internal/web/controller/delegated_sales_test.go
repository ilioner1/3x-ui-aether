package controller

import (
	"fmt"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"

	"github.com/gin-gonic/gin"

	"github.com/mhsanaei/3x-ui/v3/internal/database"
	"github.com/mhsanaei/3x-ui/v3/internal/database/dbtest"
	"github.com/mhsanaei/3x-ui/v3/internal/database/model"
	"github.com/mhsanaei/3x-ui/v3/internal/web/service/panel"
)

func TestDelegatedSalesProvisioningAndScope(t *testing.T) {
	const secret = "test-only-sales-token-not-for-deployment"
	t.Setenv(salesTokenEnv, secret)
	dbtest.InitDB(t, filepath.Join(t.TempDir(), "x-ui.db"))
	db := database.GetDB()
	group := model.DelegatedGroup{Name: "forosh"}
	plan := model.DelegatedSalesPlan{Name: "150 GiB", QuotaGiB: 150, Enabled: true}
	insert := func(row any) {
		t.Helper()
		if err := db.Create(row).Error; err != nil {
			t.Fatal(err)
		}
	}
	insert(&group)
	insert(&plan)
	inbound := model.Inbound{Settings: `{"clients":[],"decryption":"none"}`, StreamSettings:`{}`,Remark: "sales-inbound", Protocol: model.VLESS, Port: 24443, Tag: "sales-local", Enable: true}
	insert(&inbound)
	insert(&model.DelegatedInboundGrant{GroupID: group.ID, InboundID: inbound.Id})

	router := gin.New()
	router.Use(func(c *gin.Context) { c.Set("base_path", "/base/") })
	(&delegatedController{}).registerSalesAPI(router.Group(""))
	apiController := &APIController{}
	router.GET("/master-api-check", apiController.checkAPIAuth, apiController.enforceTokenScope, func(c *gin.Context) {
		c.Status(http.StatusNoContent)
	})
	call := func(method, path, token, body string) *httptest.ResponseRecorder {
		t.Helper()
		req := httptest.NewRequest(method, path, strings.NewReader(body))
		req.Header.Set("Content-Type", "application/json")
		if token != "" {
			req.Header.Set("Authorization", "Bearer "+token)
		}
		res := httptest.NewRecorder()
		router.ServeHTTP(res, req)
		return res
	}
	if res := call(http.MethodGet, "/delegate-sales/v1/catalog", "", ""); res.Code != http.StatusUnauthorized {
		t.Fatalf("the catalog accepted a missing token: %d", res.Code)
	}
	if res := call(http.MethodGet, "/master-api-check", secret, ""); res.Code != http.StatusUnauthorized {
		t.Fatalf("the master API accepted a sales token: %d", res.Code)
	}
	if res := call(http.MethodPut, "/delegate-sales/v1/settings", secret, fmt.Sprintf(`{"groupId":%d}`, group.ID)); res.Code != http.StatusOK {
		t.Fatalf("could not select a sales group: %s", res.Body.String())
	}
	wrongPlanQuota := fmt.Sprintf(`{"reference":"stale-invoice","planId":%d,"quotaGiB":100,"password":"test-password-56d6c"}`, plan.ID)
	if res := call(http.MethodPost, "/delegate-sales/v1/orders", secret, wrongPlanQuota); res.Code != http.StatusConflict {
		t.Fatalf("a changed plan quota should require reviewing the order: %d", res.Code)
	}
	body := fmt.Sprintf(`{"reference":"paid-invoice-1","planId":%d,"quotaGiB":150,"password":"test-password-56d6c"}`, plan.ID)
	for i := 0; i < 2; i++ {
		res := call(http.MethodPost, "/delegate-sales/v1/orders", secret, body)
		if res.Code != http.StatusOK || !strings.Contains(res.Body.String(), `"quotaGiB":150`) ||
			!strings.Contains(res.Body.String(), "/base/admin/?account=sale-") ||
			strings.Contains(res.Body.String(), "test-password") {
			t.Fatalf("order attempt %d: %d %s", i, res.Code, res.Body.String())
		}
	}
	res := call(http.MethodPost, "/delegate-sales/v1/orders", secret, strings.ReplaceAll(body, "test-password", "other-password"))
	if res.Code != http.StatusConflict {
		t.Fatalf("reusing a payment reference with different credentials returned %d", res.Code)
	}
	var admins []model.DelegatedAdmin
	if err := db.Find(&admins).Error; err != nil || len(admins) != 1 || admins[0].GroupID != group.ID {
		t.Fatalf("expected exactly one delegated account in its assigned group")
	}
	path := fmt.Sprintf("/delegate-sales/v1/accounts/%d/quota", admins[0].ID)
	res = call(http.MethodPut, path, secret, `{"expectedQuotaGiB":150,"quotaGiB":200}`)
	if res.Code != http.StatusOK {
		t.Fatalf("quota adjustment failed: %s", res.Body.String())
	}
	res = call(http.MethodPut, path, secret, `{"expectedQuotaGiB":150,"quotaGiB":200}`)
	if res.Code != http.StatusConflict {
		t.Fatalf("a stale quota adjustment overwrote the current plan: %d", res.Code)
	}

	scoped, err := (&panel.ApiTokenService{}).Create("Nova", model.ApiScopeSales, 0)
	if err != nil { t.Fatal(err) }
	if res := call(http.MethodGet, "/master-api-check", scoped.Token, ""); res.Code != http.StatusForbidden {
		t.Fatalf("scoped token entered master API: %d", res.Code)
	}
	if res := call(http.MethodPut, "/delegate-sales/v1/settings", scoped.Token, `{"groupId":1}`); res.Code != http.StatusForbidden {
		t.Fatalf("scoped token changed sales settings: %d", res.Code)
	}
	custom := fmt.Sprintf(`{"reference":"paid-custom","planId":0,"groupId":%d,"quotaGiB":175,"password":"test-password-56d6c"}`, group.ID)
	if res := call(http.MethodPost, "/delegate-sales/v1/orders", scoped.Token, custom); res.Code != http.StatusOK || !strings.Contains(res.Body.String(), `"quotaGiB":175`) {
		t.Fatalf("scoped custom sale failed: %d %s", res.Code, res.Body.String())
	}
	if res := call(http.MethodPost, "/delegate-sales/v1/trials", "", `{"reference":"trial-1"}`); res.Code != http.StatusUnauthorized {
		t.Fatalf("trial API accepted no credentials: %d", res.Code)
	}
	second := model.Inbound{Remark:"second-inbound",Protocol:model.VLESS,Port:24444,Tag:"sales-second",Enable:true,
		Settings:`{"clients":[],"decryption":"none"}`,StreamSettings:`{}`}
	insert(&second)
	controller := &delegatedController{}
	first, err := controller.provisionSalesTrial("trial-1")
	if err != nil || first == "" { t.Fatalf("trial provisioning failed: %q %v", first, err) }
	retry, err := controller.provisionSalesTrial("trial-1")
	if err != nil || first != retry { t.Fatalf("trial retry differs: %q %v", retry, err) }
	if _, err := controller.provisionSalesTrial("trial-2"); err != nil { t.Fatal(err) }
	var trialAdmin model.DelegatedAdmin
	if err := db.Where("username = ?", salesTrialAdmin).Take(&trialAdmin).Error; err != nil || trialAdmin.QuotaBytes != 100*delegateGiB {
		t.Fatalf("wrong trial pool: %+v %v", trialAdmin.ID, err)
	}
	var count int64
	if err := db.Model(&model.DelegatedClient{}).Where("admin_id = ?", trialAdmin.ID).Count(&count).Error; err != nil || count != 2 {
		t.Fatalf("wrong trial count: %d %v", count, err)
	}
	var record model.ClientRecord
	if err := db.Where("sub_id = ?", first).Take(&record).Error; err != nil || record.TotalGB != 150<<20 {
		t.Fatalf("wrong trial size: %d %v", record.TotalGB, err)
	}
	ids, err := controller.clients.GetInboundIdsForRecord(record.Id)
	if err != nil || len(ids) != 2 { t.Fatalf("trial did not use both inbounds: %v %v", ids, err) }
}
